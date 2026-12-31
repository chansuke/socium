//! The conversation as the agent, its providers and its saved state share
//! it: messages, their content blocks, the tools offered, and requests.
use crate::constants::DEFAULT_SYSTEM_PROMPT;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Serialize)]
pub(crate) struct AgentMessageRequest<'a> {
    pub model: &'a str,
    pub max_tokens: u32,
    pub system: &'a str,
    #[serde(serialize_with = "wire_messages")]
    pub messages: &'a [Message],
    pub tools: &'a [ToolDefinition],
    /// The conversation's request session ID, sent in the provider's
    /// `session_header`; never part of the body.
    #[serde(skip)]
    pub session: Option<&'a str>,
    /// The data of the images in `messages`; each wire puts it where its
    /// format takes images.
    #[serde(skip)]
    pub images: Option<&'a LoadedImages>,
}

/// Messages as the API takes them: role and content, never Socium's own
/// bookkeeping such as `origin`.
fn wire_messages<S: serde::Serializer>(
    messages: &&[Message],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Wire<'a> {
        role: &'a Role,
        content: &'a MessageContent,
    }
    serializer.collect_seq(messages.iter().map(|message| Wire {
        role: &message.role,
        content: &message.content,
    }))
}

impl<'a> AgentMessageRequest<'a> {
    pub fn new(
        model: &'a str,
        max_tokens: u32,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
    ) -> Self {
        Self::with_system_prompt(model, max_tokens, DEFAULT_SYSTEM_PROMPT, messages, tools)
    }

    pub fn with_system_prompt(
        model: &'a str,
        max_tokens: u32,
        system: &'a str,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
    ) -> Self {
        Self {
            model,
            max_tokens,
            system,
            messages,
            tools,
            session: None,
            images: None,
        }
    }

    /// The same request, with the data of the images its messages show.
    pub fn with_images(self, images: &'a LoadedImages) -> Self {
        Self {
            images: Some(images),
            ..self
        }
    }

    /// The images of `content` that can be sent, each with its base64 data.
    pub fn sendable_images<'c>(
        &self,
        content: &'c ToolContent,
    ) -> impl Iterator<Item = (&'c ImageRef, &'a str)> {
        let loaded = self.images;
        content
            .images()
            .iter()
            .filter_map(move |image| Some((image, loaded?.0.get(&image.file)?.as_str())))
    }

    /// The same request, sent as part of the conversation `session` names.
    pub fn in_session(self, session: &'a str) -> Self {
        Self {
            session: Some(session),
            ..self
        }
    }
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct AgentMessageResponse {
    pub content: Vec<ContentBlock>,
    /// Why the response ended, in Anthropic's terms, when it ended in a way
    /// the turn has to handle: `max_tokens` for a reply cut at the output
    /// limit.
    #[serde(skip)]
    pub stop_reason: Option<String>,
    /// Tool calls whose input was not valid JSON, with the parse error.
    /// Their `ToolUse` blocks carry an empty object and must not run.
    #[serde(skip)]
    pub invalid_tool_inputs: Vec<(String, String)>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(tag = "type")]
pub(crate) enum ContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "thinking")]
    Thinking { thinking: String, signature: String },
    /// Safety-redacted reasoning. `data` is opaque and encrypted; it is kept
    /// byte for byte and never shown.
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: ToolContent,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
    },
}

/// What a tool returned: text, and references to images shown with it.
/// Without images it is saved as the plain string it was before images
/// existed. It reads as its text; whoever sends or cuts a result must keep
/// the images as well.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "SavedToolContent", into = "SavedToolContent")]
pub(crate) struct ToolContent {
    text: String,
    images: Vec<ImageRef>,
    /// Set when a list of actions failed: how many succeeded before.
    completed: Option<usize>,
    /// The open tabs after each action of the browser that lists them. The
    /// text says the same; Anthropic's own tool takes them in this form.
    tabs: Vec<Vec<OpenTab>>,
}

/// A tab of the browser, as far as the model may know it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OpenTab {
    pub(crate) id: u32,
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) is_active: bool,
}

/// An image a tool returned, kept in a file of the session (ADR 26).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRef {
    /// Its name in the session's image directory.
    pub file: String,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    /// Size of the file.
    pub bytes: u64,
}

impl ImageRef {
    /// Input tokens the image costs: one for each 28x28 patch, as Anthropic
    /// counts them
    /// (https://platform.claude.com/docs/en/build-with-claude/vision).
    pub(crate) fn tokens(&self) -> u32 {
        self.width
            .div_ceil(28)
            .saturating_mul(self.height.div_ceil(28))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum SavedToolContent {
    Text(String),
    Parts(Vec<SavedToolPart>),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum SavedToolPart {
    Text { text: String },
    Image(ImageRef),
    Stopped { completed: usize },
    Tabs { open: Vec<OpenTab> },
}

impl From<SavedToolContent> for ToolContent {
    fn from(saved: SavedToolContent) -> Self {
        let mut content = Self::default();
        match saved {
            SavedToolContent::Text(text) => content.text = text,
            SavedToolContent::Parts(parts) => {
                for part in parts {
                    match part {
                        SavedToolPart::Text { text } => content.text.push_str(&text),
                        SavedToolPart::Image(image) => content.images.push(image),
                        SavedToolPart::Stopped { completed } => {
                            content.completed = Some(completed);
                        }
                        SavedToolPart::Tabs { open } => content.tabs.push(open),
                    }
                }
            }
        }
        content
    }
}

impl From<ToolContent> for SavedToolContent {
    fn from(content: ToolContent) -> Self {
        if content.is_only_text() {
            return Self::Text(content.text);
        }
        let tabs = content.tabs.into_iter();
        let stopped = content
            .completed
            .map(|completed| SavedToolPart::Stopped { completed });
        let text = SavedToolPart::Text { text: content.text };
        Self::Parts(
            std::iter::once(text)
                .chain(content.images.into_iter().map(SavedToolPart::Image))
                .chain(stopped)
                .chain(tabs.map(|open| SavedToolPart::Tabs { open }))
                .collect(),
        )
    }
}

impl From<String> for ToolContent {
    fn from(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }
}

impl From<&str> for ToolContent {
    fn from(text: &str) -> Self {
        text.to_string().into()
    }
}

impl std::ops::Deref for ToolContent {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

impl std::fmt::Display for ToolContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl PartialEq<str> for ToolContent {
    fn eq(&self, other: &str) -> bool {
        self.images.is_empty() && self.text == other
    }
}

impl PartialEq<&str> for ToolContent {
    fn eq(&self, other: &&str) -> bool {
        *self == **other
    }
}

impl ToolContent {
    pub(crate) fn with_images(text: String, images: Vec<ImageRef>) -> Self {
        Self {
            text,
            images,
            ..Self::default()
        }
    }

    /// Adds the open tabs after each action that lists them, in order.
    pub(crate) fn with_tabs(self, tabs: Vec<Vec<OpenTab>>) -> Self {
        Self { tabs, ..self }
    }

    pub(crate) fn tabs(&self) -> &[Vec<OpenTab>] {
        &self.tabs
    }

    /// Whether the text is all there is to save or send.
    pub(crate) fn is_only_text(&self) -> bool {
        self.images.is_empty() && self.completed.is_none() && self.tabs.is_empty()
    }

    /// Marks the result of a list of actions that failed after `completed`
    /// of them.
    pub(crate) fn stopped_after(self, completed: usize) -> Self {
        Self {
            completed: Some(completed),
            ..self
        }
    }

    /// How many actions succeeded, when a later one failed.
    pub(crate) fn completed(&self) -> Option<usize> {
        self.completed
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.text
    }

    pub(crate) fn images(&self) -> &[ImageRef] {
        &self.images
    }

    pub(crate) fn push_str(&mut self, text: &str) {
        self.text.push_str(text);
    }

    /// Cuts the text as [`elide_tool_output`] does.
    pub(crate) fn elide(&mut self, keep: usize, why: &str) {
        self.text = elide_tool_output(&self.text, keep, why);
    }

    /// Replaces `image` with words that say why it is not shown.
    pub(crate) fn omit_image(&mut self, image: &ImageRef, why: &str) {
        self.images.retain(|kept| kept != image);
        self.text.push_str(&format!(
            "\n[image of {}x{} omitted: {why}]",
            image.width, image.height
        ));
    }
}

/// The base64 data of a request's images, by file name.
#[derive(Debug, Default)]
pub(crate) struct LoadedImages(std::collections::HashMap<String, String>);

impl LoadedImages {
    pub(crate) fn contains(&self, image: &ImageRef) -> bool {
        self.0.contains_key(&image.file)
    }

    pub(crate) fn insert(&mut self, image: &ImageRef, data: String) {
        self.0.insert(image.file.clone(), data);
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub(crate) struct Message {
    pub role: Role,
    pub content: MessageContent,
    /// Which provider and model wrote an assistant message. Its thinking is
    /// sent back only to a provider that can read it (ADR 14); `None` in
    /// history saved before this was recorded, and on user messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
}

/// The registry provider name and model ID that produced a message.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub(crate) struct Origin {
    pub provider: String,
    pub model: String,
}

impl Message {
    pub fn user_text(content: String) -> Self {
        Self {
            role: Role::User,
            content: MessageContent::Text(content),
            origin: None,
        }
    }

    pub fn assistant_blocks(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::Assistant,
            content: MessageContent::Blocks(content),
            origin: None,
        }
    }

    /// An assistant message the given provider and model wrote.
    pub fn assistant_from(content: Vec<ContentBlock>, origin: Origin) -> Self {
        Self {
            origin: Some(origin),
            ..Self::assistant_blocks(content)
        }
    }

    pub fn user_blocks(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content: MessageContent::Blocks(content),
            origin: None,
        }
    }

    /// The images its tool results hold.
    pub(crate) fn images(&self) -> impl Iterator<Item = &ImageRef> {
        let blocks = match &self.content {
            MessageContent::Blocks(blocks) => blocks.as_slice(),
            MessageContent::Text(_) => &[],
        };
        blocks.iter().flat_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => content.images(),
            _ => &[],
        })
    }
}

impl ContentBlock {
    /// Thinking in either form, whose signature or data is bound to the
    /// model and the prefix it was produced after.
    pub(crate) fn is_thinking(&self) -> bool {
        matches!(
            self,
            ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
        )
    }
}

/// Removes thinking and redacted thinking blocks, whose signatures only the
/// model that produced them accepts, after the prefix they were produced
/// against. Returns how many were removed. An assistant message left empty
/// keeps a placeholder so the history stays well-formed.
pub(crate) fn strip_thinking(messages: &mut [Message]) -> usize {
    let mut removed = 0;
    for message in messages {
        let MessageContent::Blocks(blocks) = &mut message.content else {
            continue;
        };
        let before = blocks.len();
        blocks.retain(|block| !block.is_thinking());
        removed += before - blocks.len();
        if blocks.is_empty() && before > 0 {
            blocks.push(ContentBlock::Text {
                text: "(reasoning omitted)".to_string(),
            });
        }
    }
    removed
}

/// `messages` with the thinking a provider cannot read left out, or `None`
/// when it can read all of it. The saved history keeps every block, so a
/// later switch back to the model that wrote them sends them again. What is
/// left out depends only on the destination, so every block the current
/// model wrote was produced against this same projection and stays valid.
pub(crate) fn readable_thinking(
    messages: &[Message],
    reads: &dyn Fn(Option<&Origin>) -> bool,
) -> Option<Vec<Message>> {
    let unreadable = |message: &Message| {
        matches!(&message.content, MessageContent::Blocks(blocks) if blocks.iter().any(ContentBlock::is_thinking))
            && !reads(message.origin.as_ref())
    };
    if !messages.iter().any(unreadable) {
        return None;
    }
    let mut projected = messages.to_vec();
    for message in projected.iter_mut().filter(|message| unreadable(message)) {
        strip_thinking(std::slice::from_mut(message));
    }
    Some(projected)
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(untagged)]
pub(crate) enum MessageContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Role {
    User,
    Assistant,
    System,
}

/// A tool as every provider is offered it: a name, a description, and a
/// JSON Schema for the input. A provider with a built-in form of a tool,
/// such as Anthropic's text editor, swaps it in when the request is built;
/// core never holds a provider's wire format.
#[derive(Debug, Serialize, Clone)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

impl ToolDefinition {
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Keeps the head and tail of a tool output within about `keep`
/// characters, saying how much was left out and why.
pub(crate) fn elide_tool_output(text: &str, keep: usize, why: &str) -> String {
    let length = text.chars().count();
    if length <= keep {
        return text.to_string();
    }
    let head = keep / 2;
    let tail = keep - head;
    let start = text.chars().take(head).collect::<String>();
    let end = text.chars().skip(length - tail).collect::<String>();
    format!(
        "{start}\n[... {} characters omitted {why}; ask for a narrower range to see them ...]\n{end}",
        length - keep
    )
}

#[cfg(test)]
mod tests {
    use super::{
        AgentMessageRequest, ContentBlock, ImageRef, Message, MessageContent, ToolContent,
        strip_thinking,
    };
    use crate::agent::default_tools;
    use crate::constants::DEFAULT_SYSTEM_PROMPT;

    #[test]
    fn agent_message_request_serializes_default_system_prompt() {
        let messages = vec![Message::user_text("hello".to_string())];
        let tools = default_tools();
        let request = AgentMessageRequest::new("test-model", 128, &messages, &tools);

        let value = serde_json::to_value(&request).unwrap();

        assert_eq!(value["system"], DEFAULT_SYSTEM_PROMPT);
        assert!(value["system"].as_str().unwrap().contains("path:line"));
    }

    #[test]
    fn strip_thinking_keeps_other_blocks_and_never_leaves_a_message_empty() {
        let thinking = || ContentBlock::Thinking {
            thinking: "plan".into(),
            signature: "sig".into(),
        };
        let mut messages = vec![
            Message::user_text("hi".into()),
            Message::assistant_blocks(vec![
                thinking(),
                ContentBlock::Text {
                    text: "answer".into(),
                },
            ]),
            Message::assistant_blocks(vec![
                thinking(),
                ContentBlock::RedactedThinking {
                    data: "opaque".into(),
                },
            ]),
        ];

        assert_eq!(strip_thinking(&mut messages), 3);
        let blocks = |message: &Message| match &message.content {
            MessageContent::Blocks(blocks) => blocks.clone(),
            MessageContent::Text(_) => panic!("expected blocks"),
        };
        assert_eq!(
            blocks(&messages[1]),
            [ContentBlock::Text {
                text: "answer".into()
            }]
        );
        assert_eq!(
            blocks(&messages[2]),
            [ContentBlock::Text {
                text: "(reasoning omitted)".into()
            }]
        );
        assert_eq!(strip_thinking(&mut messages), 0);
    }

    #[test]
    fn a_result_without_images_is_saved_as_the_string_it_always_was() {
        let saved = serde_json::json!({
            "type": "tool_result", "tool_use_id": "t", "content": "Path: a.rs",
        });
        let block: ContentBlock = serde_json::from_value(saved.clone()).unwrap();
        assert!(
            matches!(&block, ContentBlock::ToolResult { content, .. } if *content == "Path: a.rs")
        );
        assert_eq!(serde_json::to_value(&block).unwrap(), saved);
    }

    #[test]
    fn a_result_that_stopped_part_way_keeps_how_far_it_got() {
        let content = ToolContent::from("failed").stopped_after(2);
        let saved = serde_json::to_string(&content).unwrap();
        let read: ToolContent = serde_json::from_str(&saved).unwrap();
        assert_eq!(read, content);
        assert_eq!(read.completed(), Some(2));
    }

    #[test]
    fn a_result_keeps_the_tabs_after_each_action() {
        let tab = |id| super::OpenTab {
            id,
            title: "T".into(),
            url: "http://a.test/".into(),
            is_active: true,
        };
        let content = ToolContent::from("opened").with_tabs(vec![vec![tab(1)], vec![tab(2)]]);
        let saved = serde_json::to_string(&content).unwrap();
        let read: ToolContent = serde_json::from_str(&saved).unwrap();
        assert_eq!(read, content);
    }

    #[test]
    fn a_result_with_images_round_trips_their_references() {
        let image = ImageRef {
            file: "0a.png".into(),
            media_type: "image/png".into(),
            width: 1600,
            height: 900,
            bytes: 12,
        };
        assert_eq!(image.tokens(), 58 * 33);
        let content = ToolContent::with_images("a chart".into(), vec![image]);

        let saved = serde_json::to_value(&content).unwrap();

        assert_eq!(
            saved,
            serde_json::json!([
                {"type": "text", "text": "a chart"},
                {"type": "image", "file": "0a.png", "media_type": "image/png",
                 "width": 1600, "height": 900, "bytes": 12},
            ])
        );
        assert_eq!(
            serde_json::from_value::<ToolContent>(saved).unwrap(),
            content
        );
    }

    #[test]
    fn redacted_thinking_round_trips_its_opaque_data_unchanged() {
        let data = "EmwKAhgBEgy3va3pzix/LafPsn4aDFIT2Xlxh0L5L8rLVyIwxtE3rAFBa8cr3qpP";
        let wire = serde_json::json!({"type": "redacted_thinking", "data": data});

        let block: ContentBlock = serde_json::from_value(wire.clone()).unwrap();

        assert_eq!(block, ContentBlock::RedactedThinking { data: data.into() });
        assert!(block.is_thinking());
        assert_eq!(serde_json::to_value(&block).unwrap(), wire);
    }
}
