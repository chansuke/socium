pub mod anthropic;
pub(crate) mod computer;
pub mod error;
pub(crate) mod google;
pub(crate) mod openai_chat;
pub(crate) mod openai_responses;
pub(crate) mod sse;
#[cfg(test)]
pub(crate) mod test_server;
pub(crate) mod toolset;

use crate::conversation::{AgentMessageRequest, AgentMessageResponse};
use crate::models::{ModelConfig, ProviderConfig, Wire};
use crate::providers::anthropic::AnthropicProvider;
use crate::providers::error::ProviderError;
use crate::providers::google::GoogleProvider;
use crate::providers::openai_chat::OpenAiChatProvider;
use crate::providers::openai_responses::OpenAiResponsesProvider;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Token counts reported by the provider for a single model call.
/// Mirrors the Anthropic `usage` payload; providers that do not report
/// usage leave it absent on the response.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cache_creation_input_tokens: u32,
    pub cache_read_input_tokens: u32,
}

impl TokenUsage {
    /// Prompt-side total as the API meters it: live input plus cache
    /// writes and cache reads.
    pub fn total_input_tokens(&self) -> u32 {
        self.input_tokens
            .saturating_add(self.cache_creation_input_tokens)
            .saturating_add(self.cache_read_input_tokens)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderCapabilities {
    pub supports_tools: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Anthropic,
    OpenAiChat,
    OpenAiResponses,
    Google,
}

pub(crate) struct ProviderResponse {
    pub message: AgentMessageResponse,
    pub streamed_text: bool,
    /// Measured usage for this call, when the provider reports it.
    pub usage: Option<TokenUsage>,
}

/// What a streamed content block holds, known when the block opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BlockKind {
    Text,
    Thinking,
    ToolUse { id: String, name: String },
}

/// Incremental view of a streaming response. Text and thinking deltas are
/// what the UI shows; tool input deltas are display-only, and the complete,
/// validated input still arrives in the final response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProviderEvent {
    BlockStarted {
        index: usize,
        kind: BlockKind,
    },
    TextDelta {
        index: usize,
        text: String,
    },
    ThinkingDelta {
        index: usize,
        text: String,
    },
    ToolInputDelta {
        index: usize,
        partial_json: String,
    },
    BlockFinished {
        index: usize,
    },
    MessageFinished {
        stop_reason: String,
        usage: Option<TokenUsage>,
    },
    /// One provider stream event exactly as received, for inspection.
    Raw {
        json: String,
    },
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Anthropic => "anthropic",
            Self::OpenAiChat => "openai-chat",
            Self::OpenAiResponses => "openai-responses",
            Self::Google => "google",
        };
        write!(f, "{name}")
    }
}

/// A model provider: identity, capabilities, and streaming message
/// transport behind one dyn-compatible interface.
#[async_trait::async_trait]
pub(crate) trait Provider: Send + Sync {
    fn kind(&self) -> ProviderKind;
    /// Name shown in progress and errors: the registry provider name.
    fn label(&self) -> String {
        self.kind().to_string()
    }
    fn capabilities(&self) -> ProviderCapabilities;
    /// Configuration problems that were tolerated at construction and
    /// should be shown to the user once.
    fn startup_warnings(&self) -> Vec<String> {
        Vec::new()
    }
    /// Whether this provider accepts thinking that `origin` wrote; `None`
    /// is history saved before origins were recorded. By default only its
    /// own, from any of its models.
    fn reads_thinking_from(&self, origin: Option<&crate::conversation::Origin>) -> bool {
        origin.is_some_and(|origin| origin.provider == self.label())
    }
    async fn send_message(
        &self,
        client: &reqwest::Client,
        request: &AgentMessageRequest<'_>,
        on_delta: &mut (dyn FnMut(ProviderEvent) + Send),
    ) -> Result<ProviderResponse, ProviderError>;
}

/// Builds the provider for `model`, reading its API key through `lookup`
/// so a missing key is reported before the first request.
pub(crate) fn build_provider(
    provider: &ProviderConfig,
    model: &ModelConfig,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Box<dyn Provider>, ProviderError> {
    match provider.wire {
        Wire::Anthropic => Ok(Box::new(AnthropicProvider::from_config(
            provider, model, lookup,
        )?)),
        Wire::OpenAiChat => Ok(Box::new(OpenAiChatProvider::from_config(
            provider, model, lookup,
        )?)),
        Wire::OpenAiResponses => Ok(Box::new(OpenAiResponsesProvider::from_config(
            provider, model, lookup,
        )?)),
        Wire::Google => Ok(Box::new(GoogleProvider::from_config(
            provider, model, lookup,
        )?)),
    }
}

/// Whether a response with this stop reason may be used. A reply cut at
/// the output limit is kept when it calls no tool, since its text is
/// complete as far as it goes; a tool call cut there may be truncated.
pub(crate) fn stop_reason_allows_release(
    stop_reason: Option<&str>,
    has_tools: bool,
) -> Result<(), ProviderError> {
    match stop_reason {
        Some("tool_use") if has_tools => Ok(()),
        Some("end_turn" | "stop_sequence") if !has_tools => Ok(()),
        Some("max_tokens") if !has_tools => Ok(()),
        Some("max_tokens") => Err(ProviderError::Stream(
            "Response stopped at the output token limit (stop reason: max_tokens) while writing a tool call; \
             raise MAX_TOKENS or the model's max_output_tokens"
                .into(),
        )),
        Some("refusal") => Err(ProviderError::Stream(
            "The model declined to continue (stop reason: refusal)".into(),
        )),
        Some("model_context_window_exceeded") => Err(ProviderError::Stream(
            "The request filled the model's context window; run /compact and continue".into(),
        )),
        Some(reason) => Err(ProviderError::Stream(format!(
            "Response stopped without safe completion (stop reason: {reason})"
        ))),
        None => Err(ProviderError::Stream(
            "Response ended without a stop reason".into(),
        )),
    }
}

/// An image as the `data:` URL the OpenAI wires take.
pub(crate) fn data_url(image: &crate::conversation::ImageRef, data: &str) -> String {
    format!("data:{};base64,{data}", image.media_type)
}

/// `Authorization: Bearer <key>`, marked sensitive so it is never logged.
pub(crate) fn bearer(api_key: &str) -> Result<reqwest::header::HeaderValue, ProviderError> {
    let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {api_key}"))
        .map_err(|_| ProviderError::Api("Invalid API key header".into()))?;
    value.set_sensitive(true);
    Ok(value)
}

/// `http_request` with the conversation's session ID in `header`, when the
/// provider names one and the request belongs to a conversation.
pub(crate) fn with_session(
    http_request: reqwest::RequestBuilder,
    header: Option<&reqwest::header::HeaderName>,
    request: &AgentMessageRequest<'_>,
) -> reqwest::RequestBuilder {
    match (header, request.session) {
        (Some(header), Some(session)) => http_request.header(header, session),
        _ => http_request,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::Message;
    use crate::models::ModelRegistry;
    use crate::providers::test_server::{serve_once, serve_then_hang_up};
    use serde_json::json;

    /// A provider for a loopback server; `header` is a line of its
    /// registry entry, or empty.
    fn local_provider(wire: &str, base_url: &str, header: &str) -> Box<dyn Provider> {
        let registry = ModelRegistry::from_toml(&format!(
            "[providers.local]\nwire = \"{wire}\"\nbase_url = \"{base_url}\"\n{header}[[models]]\nalias = \"m\"\nprovider = \"local\"\nid = \"local-model\""
        ))
        .unwrap();
        build_provider(
            registry.provider("local").unwrap(),
            registry.find("m").unwrap(),
            &|_| None,
        )
        .unwrap()
    }

    /// What `wire` makes of `body` when the connection closes right after
    /// it, before the end of the response.
    async fn reply_cut_after(wire: &str, body: &str) -> Result<ProviderResponse, ProviderError> {
        let base_url = serve_then_hang_up(body).await;
        let messages = [Message::user_text("hi".into())];
        local_provider(wire, &base_url, "")
            .send_message(
                &crate::test_support::http_client(),
                &AgentMessageRequest::new("local-model", 10, &messages, &[]),
                &mut |_| {},
            )
            .await
    }

    /// The events of a whole reply that says "done" and stops for `stop`,
    /// the last one the event that ends it.
    fn whole_reply(wire: &str, stop: &str) -> Vec<String> {
        let events = match wire {
            "anthropic" => vec![
                json!({"type": "message_start", "message": {}}),
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "done"}}),
                json!({"type": "content_block_stop", "index": 0}),
                json!({"type": "message_delta", "delta": {"stop_reason": stop}}),
                json!({"type": "message_stop"}),
            ],
            "openai-chat" => vec![
                json!({"choices": [{"index": 0, "delta": {"content": "done"}}]}),
                json!({"choices": [{"index": 0, "delta": {}, "finish_reason": stop}]}),
            ],
            "openai-responses" => vec![
                json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message"}}),
                json!({"type": "response.output_text.delta", "output_index": 0, "delta": "done"}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "content": [{"type": "output_text", "text": "done"}]}}),
                json!({"type": stop, "response": {}}),
            ],
            _ => vec![
                json!({"candidates": [{"content": {"parts": [{"text": "done"}]}}]}),
                json!({"candidates": [{"finishReason": stop}]}),
            ],
        };
        let mut events = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<Vec<_>>();
        if wire == "openai-chat" {
            events.push("data: [DONE]\n\n".into());
        }
        events
    }

    /// What `wire` sends for a tool result with one image.
    async fn sent_with_an_image(wire: &str) -> serde_json::Value {
        use crate::conversation::{ContentBlock, ImageRef, LoadedImages, ToolContent};
        let image = ImageRef {
            file: "0a.png".into(),
            media_type: "image/png".into(),
            width: 4,
            height: 4,
            bytes: 3,
        };
        let mut loaded = LoadedImages::default();
        loaded.insert(&image, "QUJD".into());
        let messages = [
            Message::user_text("look".into()),
            Message::assistant_blocks(vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "shot".into(),
                input: json!({}),
            }]),
            Message::user_blocks(vec![
                ContentBlock::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: ToolContent::with_images("a chart".into(), vec![image]),
                    is_error: None,
                },
                ContentBlock::Text {
                    text: "go on".into(),
                },
            ]),
        ];
        let (base_url, server) = serve_once("200 OK", String::new()).await;
        // Only the request matters; the empty reply is an error.
        let _ = local_provider(wire, &base_url, "")
            .send_message(
                &crate::test_support::http_client(),
                &AgentMessageRequest::new("local-model", 10, &messages, &[]).with_images(&loaded),
                &mut |_| {},
            )
            .await;
        let request = server.await.unwrap();
        let (_, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(!body.contains("0a.png"), "{wire}: {body}");
        serde_json::from_str(body).unwrap()
    }

    #[tokio::test]
    async fn each_wire_puts_a_tools_image_where_its_format_takes_one() {
        let url = "data:image/png;base64,QUJD";

        let body = sent_with_an_image("anthropic").await;
        assert_eq!(
            body["messages"][2]["content"],
            json!([
                {"type": "tool_result", "tool_use_id": "call_1", "content": [
                    {"type": "text", "text": "a chart"},
                    {"type": "image", "source":
                        {"type": "base64", "media_type": "image/png", "data": "QUJD"}},
                ]},
                {"type": "text", "text": "go on"},
            ])
        );

        let body = sent_with_an_image("openai-responses").await;
        assert_eq!(
            body["input"][2],
            json!({"type": "function_call_output", "call_id": "call_1", "output": [
                {"type": "input_text", "text": "a chart"},
                {"type": "input_image", "image_url": url},
            ]})
        );

        let body = sent_with_an_image("openai-chat").await;
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(
            messages[3..],
            [
                json!({"role": "tool", "tool_call_id": "call_1", "content": "a chart"}),
                json!({"role": "user", "content": [
                    {"type": "text", "text": "Image 1 of the result of tool call call_1:"},
                    {"type": "image_url", "image_url": {"url": url}},
                ]}),
                json!({"role": "user", "content": "go on"}),
            ]
        );

        let body = sent_with_an_image("google").await;
        assert_eq!(
            body["contents"][2]["parts"],
            json!([
                {"functionResponse": {"name": "shot", "response": {"result": "a chart"},
                    "parts": [{"inlineData": {"mimeType": "image/png", "data": "QUJD"}}]}},
                {"text": "go on"},
            ])
        );
    }

    #[tokio::test]
    async fn a_reply_that_ended_before_its_body_broke_off_is_kept() {
        for (wire, stop, refused) in [
            ("anthropic", "end_turn", "refusal"),
            ("openai-chat", "stop", "content_filter"),
            (
                "openai-responses",
                "response.completed",
                "response.incomplete",
            ),
            ("google", "STOP", "SAFETY"),
        ] {
            let events = whole_reply(wire, stop);
            let whole = events.concat();
            for rest in ["", "data: {\"ty", ": keep-al"] {
                let reply = reply_cut_after(wire, &format!("{whole}{rest}")).await;
                let content = reply.unwrap_or_else(|err| panic!("{wire}: {err}")).message;
                assert_eq!(
                    content.content,
                    [crate::conversation::ContentBlock::Text {
                        text: "done".into()
                    }],
                    "{wire}"
                );
            }

            // Cut anywhere before the event that ends it, or inside that
            // event, the reply is not whole and is asked for again.
            let (end, start) = events.split_last().unwrap();
            for cut in 0..=start.len() {
                for part in ["", &end[..end.len() - 1]] {
                    let body = format!("{}{part}", start[..cut].concat());
                    let err = reply_cut_after(wire, &body).await.err();
                    let err = err.unwrap_or_else(|| panic!("{wire} kept {body}"));
                    assert!(err.is_retryable(), "{wire}: {err}");
                }
            }

            // One that ended for a reason that keeps it from being used is
            // still refused.
            let body = whole_reply(wire, refused).concat();
            let err = reply_cut_after(wire, &body).await.err();
            let err = err.unwrap_or_else(|| panic!("{wire} kept {body}"));
            assert!(!err.is_retryable(), "{wire}: {err}");
        }
    }

    /// The request every wire sends to a loopback server, as received.
    async fn received(wire: &str, session_header: Option<&str>, session: Option<&str>) -> String {
        let (base_url, server) = serve_once("500 Internal Server Error", String::new()).await;
        let header = session_header
            .map(|name| format!("session_header = \"{name}\"\n"))
            .unwrap_or_default();
        let provider = local_provider(wire, &base_url, &header);
        let messages = [Message::user_text("hi".into())];
        let request = AgentMessageRequest::new("local-model", 10, &messages, &[]);
        let request = match session {
            Some(session) => request.in_session(session),
            None => request,
        };
        let _ = provider
            .send_message(
                &crate::provider_http_client().unwrap(),
                &request,
                &mut |_| {},
            )
            .await;
        server.await.unwrap().to_ascii_lowercase()
    }

    #[tokio::test]
    async fn every_wire_names_socium_and_sends_the_session_only_where_configured() {
        for wire in ["anthropic", "openai-chat", "openai-responses", "google"] {
            let sent = received(wire, Some("X-OpenCode-Session"), Some("abc_DEF-123")).await;
            assert!(
                sent.contains("\r\nx-opencode-session: abc_def-123\r\n"),
                "{wire}: {sent}"
            );
            let agent = format!("\r\nuser-agent: socium/{}\r\n", env!("CARGO_PKG_VERSION"));
            assert!(sent.contains(&agent), "{wire}: {sent}");
            // Never in the body.
            assert_eq!(sent.matches("abc_def-123").count(), 1, "{wire}: {sent}");

            let unset = received(wire, None, Some("abc_DEF-123")).await;
            assert!(!unset.contains("x-opencode-session"), "{wire}: {unset}");
            let outside = received(wire, Some("x-opencode-session"), None).await;
            assert!(!outside.contains("x-opencode-session"), "{wire}: {outside}");
        }
    }
}
