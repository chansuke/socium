use crate::activity::{
    ActivityClock, ActivityKind, RoundActivity, summarize_tool_input, summarize_tool_result,
};
use crate::agent::subagent::catalog::SubagentCatalog;
use crate::agent::subagent::run_subagent;
use crate::agent::verify::TurnVerificationTracker;
use crate::constants::{
    AGENT_TOOL_NAME, MAX_CONCURRENT_SUBAGENTS, MAX_OUTPUT_LIMIT_CONTINUATIONS, MAX_TOOL_ROUNDS,
    OUTPUT_LIMIT_CONTINUATION_PROMPT, OUTPUT_LIMIT_PLACEHOLDER, PLAN_TOOL_NAME,
};
use crate::conversation::ToolDefinition;
use crate::conversation::{AgentMessageRequest, ContentBlock, Message};
use crate::dispatch::{ToolCall, run_tool_call_on_blocking_thread};
use crate::error::AgentError;
use crate::plan::PlanLedger;
use crate::progress::AgentProgress;
use crate::providers::error::ProviderError;
use crate::providers::{Provider, ProviderEvent, TokenUsage};
use crate::tool_error::ToolError;
use serde_json::Value;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::task::Poll;
use std::time::Instant;

#[derive(Clone, Copy)]
pub(crate) struct TurnContext<'a> {
    pub(crate) provider: &'a dyn Provider,
    pub(crate) client: &'a reqwest::Client,
    pub(crate) model: &'a str,
    pub(crate) system: &'a str,
    /// The project's framed instruction file, appended to subagent
    /// prompts; empty when there is none.
    pub(crate) project_instructions: &'a str,
    pub(crate) context_window: Option<u32>,
    pub(crate) max_tokens: u32,
    /// See [`crate::agent::context::ContextBudget::estimate_scale`].
    pub(crate) estimate_scale: f32,
    /// The provider and model ID that summarize a subagent's history when
    /// it no longer fits.
    pub(crate) compaction: (&'a dyn Provider, &'a str),
    /// The model's `compact_at_tokens`.
    pub(crate) compact_at_tokens: Option<u32>,
    /// `COMPACTION_TOKEN_THRESHOLD`, which replaces every model's.
    pub(crate) compaction_threshold_override: Option<u32>,
    /// Rounds an earlier call already made for the same run, as when a
    /// subagent goes on after its history was summarized: numbering
    /// continues from them and `MAX_TOOL_ROUNDS` counts them.
    pub(crate) rounds_done: usize,
    /// The tools offered to the model; a call to any other is refused.
    pub(crate) tools: &'a [ToolDefinition],
    /// The types the `agent` tool can start.
    pub(crate) subagents: &'a SubagentCatalog,
    pub(crate) control: &'a crate::TaskControl,
    pub(crate) settings: &'a crate::settings::Settings,
    pub(crate) workspace_root: &'a Path,
    /// The main agent's turn, which a subagent's edits belong to as well.
    pub(crate) edit_origin: Option<&'a crate::tools::edit_history::EditOrigin>,
    /// The session whose subagent records the `agent` tool saves and
    /// resumes.
    pub(crate) session_id: &'a str,
    /// The conversation's request session ID, which providers with a
    /// `session_header` send; subagents share the main conversation's.
    pub(crate) request_session: &'a str,
    pub(crate) clock: ActivityClock,
    /// The search endpoint and key, when `web_search` is offered.
    pub(crate) web_search: Option<&'a crate::tools::web_search::WebSearch>,
    /// The MCP servers whose tools are among `tools`; the main agent's
    /// alone, so `None` for subagents.
    pub(crate) mcp: Option<&'a std::sync::Arc<crate::mcp::McpRegistry>>,
    /// Desktop control, which only the main agent has.
    pub(crate) desktop: Option<&'a std::sync::Arc<crate::desktop::DesktopControl>>,
    /// The browser tools, which only the main agent has.
    pub(crate) browser: Option<&'a std::sync::Arc<crate::browser::BrowserControl>>,
    /// Whether the model reads images: the `vision` feature.
    pub(crate) vision: bool,
    /// Whether the main agent is nudged once before stopping with unverified
    /// workspace edits.
    pub(crate) verify_before_stop: bool,
}

pub(crate) struct TurnOutcome {
    pub(crate) assistant_text_chunks: Vec<String>,
    /// Usage measured on the last model call of the turn; approximates the
    /// prompt size the next turn will start from.
    pub(crate) last_usage: Option<TokenUsage>,
    /// Things the user should know about how the turn ended, such as an
    /// answer cut at the output limit.
    pub(crate) notices: Vec<String>,
    /// Measured input per estimated token on the last call, when measured.
    pub(crate) estimate_scale: Option<f32>,
}

/// Further attempts after a retryable failure before any output arrived.
pub(super) const MAX_RETRIES: u32 = 5;
/// Times in a row a reply that broke off is asked for again. Fewer, since
/// each broken reply may be charged for the output it already sent.
const MAX_REASKS: u32 = 3;
/// Replaces the user message that holds this round's tool results, which the
/// round pushed before its first tool ran.
fn set_round_results(messages: &mut [Message], results: &[ContentBlock]) {
    *messages
        .last_mut()
        .expect("the round pushes its results message before any tool runs") =
        Message::user_blocks(results.to_vec());
}

const MAX_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

/// How long to wait before the `attempt`-th retry, from 1.
pub(super) fn retry_delay(err: &ProviderError, attempt: u32) -> std::time::Duration {
    err.retry_after()
        .unwrap_or(std::time::Duration::from_secs(1 << attempt))
        .min(MAX_RETRY_DELAY)
}

/// `plan` is the main agent's plan, lent for this turn; a subagent's turn
/// gets `None` and is never offered `update_plan`. `TurnContext` stays
/// plan-free, so a child context built from it cannot reach the plan. The
/// main agent's turn alone, the one with a plan ledger, takes what the
/// user types while it runs (`TaskControl::steer`). `verifier` is the
/// caller's, so it still knows the turn's edits after a compaction.
pub(crate) async fn run_agent_turn<F>(
    ctx: &TurnContext<'_>,
    messages: &mut Vec<Message>,
    mut plan: Option<&mut PlanLedger>,
    verifier: &mut TurnVerificationTracker,
    on_progress: &mut F,
    checkpoint: &mut (impl FnMut(&[Message], serde_json::Value) -> std::io::Result<()> + Send),
) -> Result<TurnOutcome, AgentError>
where
    F: FnMut(AgentProgress) + Send,
{
    let supports_tools = ctx.provider.capabilities().supports_tools;
    let mut finished = false;
    let mut assistant_text_chunks = Vec::new();
    let mut last_usage = None;
    let mut notices = Vec::new();
    let mut estimate_scale = None;
    let mut interruptions = 0;
    let mut continuations = 0;
    let clock = ctx.clock;
    let first_request_messages = messages.len();
    let images = ctx.vision.then(|| {
        crate::images::ImageStore::new(crate::session::session_file(
            ctx.workspace_root,
            ctx.session_id,
            crate::images::IMAGES_DIR_NAME,
        ))
    });
    let mut loaded_images = crate::conversation::LoadedImages::default();
    for round in ctx.rounds_done..MAX_TOOL_ROUNDS {
        let round_number = round + 1;
        let emit = |on_progress: &mut F, kind: ActivityKind| {
            on_progress(AgentProgress::Activity(clock.event(round_number, kind)));
        };
        validate_protocol(messages)?;
        let budget =
            crate::agent::context::resolve_context_budget(ctx.context_window, ctx.max_tokens)
                .with_scale(estimate_scale.unwrap_or(ctx.estimate_scale));
        let limit = budget.input_budget_tokens();
        let mut estimate = budget.estimate(ctx.model, messages, ctx.tools);
        let mut output_cut = false;
        if estimate > limit
            && let Some(Message {
                content: crate::conversation::MessageContent::Blocks(results),
                role: crate::conversation::Role::User,
                ..
            }) = messages.last_mut()
        {
            // The newest results overflowed. Nothing was produced against
            // them yet, so cutting them leaves every thinking block valid;
            // the history keeps what the model is shown.
            let excess = crate::agent::context::excess_characters(
                ctx.model,
                estimate - limit,
                budget.estimate_scale,
            );
            output_cut = crate::agent::context::shrink_tool_results(results, excess) > 0;
            if output_cut {
                estimate = budget.estimate(ctx.model, messages, ctx.tools);
            }
        }
        if estimate > limit {
            return Err(AgentError::ContextFull {
                message: format!(
                    "The context window filled during the tool loop (about {estimate} of {limit} tokens)"
                ),
                rounds_done: round,
                estimate_scale: budget.estimate_scale,
            });
        }
        // A long turn in a large window would otherwise resend all of it
        // every round. The caller compacted before the first request, and
        // cut results are shown to the model before they are summarized.
        let threshold = ctx.compaction_threshold_override.unwrap_or_else(|| {
            crate::agent::compaction::compaction_threshold_tokens(limit, ctx.compact_at_tokens)
        });
        // Providers also refuse a request with too many images, however few
        // tokens they are.
        let images_full =
            ctx.vision && crate::images::over_request_limit(messages, budget.context_window_tokens);
        if (estimate >= threshold || images_full)
            && !output_cut
            && messages.len() > first_request_messages
            && crate::agent::compaction::frees_more_than_it_keeps(
                messages,
                ctx.model,
                budget.estimate_scale,
            )
        {
            return Err(AgentError::ContextFull {
                message: if images_full {
                    "The history holds as many images as one request may".into()
                } else {
                    format!(
                        "The history reached the compaction threshold (about {estimate} of {threshold} tokens)"
                    )
                },
                rounds_done: round,
                estimate_scale: budget.estimate_scale,
            });
        }
        // Only a request that will be sent starts its round: one that does
        // not fit is sent in this same round once the history is summarized.
        on_progress(AgentProgress::ModelRequestStarted {
            round: round_number,
            provider: ctx.provider.label(),
        });
        emit(
            on_progress,
            ActivityKind::RoundStarted {
                model: ctx.model.to_string(),
            },
        );
        if output_cut {
            emit(
                on_progress,
                ActivityKind::Warning {
                    message: "Tool output was cut to fit the context window".into(),
                },
            );
        }
        let estimated_input = crate::agent::context::estimate_request_tokens(
            ctx.model,
            ctx.max_tokens,
            messages,
            ctx.tools,
        );
        // Thinking another provider or model wrote stays in the history
        // but is not sent where it cannot be read.
        let shown = crate::images::load(images.as_ref(), messages, &mut loaded_images);
        let shown = shown.as_deref().unwrap_or(messages);
        let readable = crate::conversation::readable_thinking(shown, &|origin| {
            ctx.provider.reads_thinking_from(origin)
        });
        let message_request = AgentMessageRequest::with_system_prompt(
            ctx.model,
            ctx.max_tokens,
            ctx.system,
            readable.as_deref().unwrap_or(shown),
            // A model that rejects tool definitions is sent none.
            if supports_tools { ctx.tools } else { &[] },
        )
        .in_session(ctx.request_session)
        .with_images(&loaded_images);
        let mut attempt = 0;
        let (result, received) = loop {
            let mut round_activity = RoundActivity::start();
            let mut received = false;
            let mut on_delta = |event: ProviderEvent| {
                match &event {
                    ProviderEvent::TextDelta { text, .. } => {
                        received = true;
                        on_progress(AgentProgress::AssistantText { text: text.clone() })
                    }
                    ProviderEvent::ThinkingDelta { text, .. } => {
                        received = true;
                        on_progress(AgentProgress::ThinkingText { text: text.clone() })
                    }
                    ProviderEvent::Raw { json } => on_progress(AgentProgress::RawProviderEvent {
                        turn_id: clock.turn_id(),
                        round: round_number,
                        json: json.clone(),
                    }),
                    ProviderEvent::BlockStarted { .. } | ProviderEvent::ToolInputDelta { .. } => {
                        received = true
                    }
                    _ => {}
                }
                for kind in round_activity.apply(event) {
                    on_progress(AgentProgress::Activity(clock.event(round_number, kind)));
                }
            };
            let result = tokio::select! {
                biased;
                _ = ctx.control.cancelled() => Err(AgentError::Cancelled),
                result = ctx.provider.send_message(ctx.client, &message_request, &mut on_delta) => result.map_err(AgentError::from),
            };
            // Nothing was shown, so the retry stays in this round; the
            // request has no side effects of its own.
            if let Err(AgentError::Provider(err)) = &result
                && err.is_retryable()
                && !received
                && attempt < MAX_RETRIES
            {
                attempt += 1;
                let delay = retry_delay(err, attempt);
                emit(
                    on_progress,
                    ActivityKind::Warning {
                        message: format!(
                            "{err}; retrying in {}s (attempt {} of {})",
                            delay.as_secs(),
                            attempt + 1,
                            MAX_RETRIES + 1
                        ),
                    },
                );
                ctx.control.pause(delay).await;
                if ctx.control.is_cancelled() {
                    break (Err(AgentError::Cancelled), received);
                }
                continue;
            }
            // A response that ended without message_stop (an error, a
            // cancellation, or a provider that does not stream) closes here.
            for kind in round_activity.finish(None, result.as_ref().ok().and_then(|r| r.usage)) {
                emit(on_progress, kind);
            }
            break (result, received);
        };
        // A reply that broke off is in neither the history nor the saved
        // intent, and none of its calls ran, so the same request is safe to
        // send again. It is a round of its own, so the last round has no
        // other attempt: what was shown of the broken one stays, and its
        // call counts as one without usage.
        if let Err(AgentError::Provider(err)) = &result
            && err.is_retryable()
            && received
            && interruptions < MAX_REASKS
            && round_number < MAX_TOOL_ROUNDS
        {
            interruptions += 1;
            let delay = std::time::Duration::from_secs(1 << interruptions);
            let message = format!(
                "The reply broke off ({err}); asking again in {}s (attempt {} of {})",
                delay.as_secs(),
                interruptions + 1,
                MAX_REASKS + 1
            );
            emit(
                on_progress,
                ActivityKind::Warning {
                    message: message.clone(),
                },
            );
            on_progress(AgentProgress::ReplyInterrupted { message });
            if !ctx.control.pause(delay).await {
                return Err(AgentError::Cancelled);
            }
            continue;
        }
        let response = result?;
        interruptions = 0;
        if let Some(usage) = response.usage {
            last_usage = Some(usage);
            estimate_scale =
                crate::agent::context::estimate_scale(usage.total_input_tokens(), estimated_input)
                    .or(estimate_scale);
        }
        let assistant_blocks = response.message.content;
        let invalid_inputs = response.message.invalid_tool_inputs;
        // Every provider fails a reply cut while it wrote a tool call, so a
        // cut reply here holds only text and thinking.
        let cut = response.message.stop_reason.as_deref() == Some("max_tokens");
        let continue_cut = cut
            && continuations < MAX_OUTPUT_LIMIT_CONTINUATIONS
            && round_number < MAX_TOOL_ROUNDS
            && !assistant_blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse { .. }));
        if continue_cut {
            continuations += 1;
            emit(
                on_progress,
                ActivityKind::Warning {
                    message: format!(
                        "The answer stopped at the output limit of {} tokens; asking the model to continue ({continuations} of {MAX_OUTPUT_LIMIT_CONTINUATIONS})",
                        ctx.max_tokens
                    ),
                },
            );
        } else if cut {
            let notice = format!(
                "The answer stopped at the output limit of {} tokens; raise MAX_TOKENS or the model's max_output_tokens, or ask it to continue.",
                ctx.max_tokens
            );
            emit(
                on_progress,
                ActivityKind::Warning {
                    message: notice.clone(),
                },
            );
            notices.push(notice);
        } else {
            continuations = 0;
        }

        let message_text = extract_text(&assistant_blocks);
        if !response.streamed_text && !message_text.is_empty() {
            on_progress(AgentProgress::AssistantText {
                text: message_text.clone(),
            });
            assistant_text_chunks.push(message_text);
        } else if !message_text.is_empty() {
            assistant_text_chunks.push(message_text);
        }

        let calls: Vec<_> = assistant_blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolUse { id, name, input } => {
                    Some((id.clone(), name.clone(), input.clone()))
                }
                _ => None,
            })
            .collect();
        let mut ids = std::collections::HashSet::new();
        if calls
            .iter()
            .any(|(id, _, _)| id.is_empty() || !ids.insert(id.clone()))
        {
            return Err(crate::providers::error::ProviderError::Stream(
                "Duplicate/empty tool call ID".into(),
            )
            .into());
        }
        messages.push(Message::assistant_from(
            if continue_cut {
                continued_reply(assistant_blocks)
            } else {
                assistant_blocks
            },
            crate::conversation::Origin {
                provider: ctx.provider.label(),
                model: ctx.model.to_string(),
            },
        ));
        // Persist intent before side effects. On restart unresolved calls become
        // explicitly unknown results and are never automatically re-executed.
        checkpoint(
            messages,
            serde_json::json!({"type":"assistant_intent","round":round+1,"attempt":1}),
        )?;
        if continue_cut {
            messages.push(Message::user_blocks(vec![ContentBlock::Text {
                text: OUTPUT_LIMIT_CONTINUATION_PROMPT.into(),
            }]));
            checkpoint(
                messages,
                serde_json::json!({"type":"output_limit_continued","round":round+1}),
            )?;
            if ctx.control.is_cancelled() {
                return Err(AgentError::Cancelled);
            }
            continue;
        }
        if !supports_tools || calls.is_empty() {
            if ctx.verify_before_stop
                && supports_tools
                && plan.is_some()
                && round_number < MAX_TOOL_ROUNDS
                && response.message.stop_reason.as_deref() != Some("max_tokens")
                && ctx.tools.iter().any(|tool| tool.name() == "run_command")
                && let Some(rejection) =
                    verifier.check_before_stop(ctx.workspace_root, plan.as_deref())
            {
                assistant_text_chunks.clear();
                messages.push(Message::user_text(rejection.prompt));
                checkpoint(
                    messages,
                    serde_json::json!({
                        "type": "verify_rejected",
                        "round": round + 1,
                        "attempt": rejection.attempt,
                        "reason": &rejection.reason,
                    }),
                )?;
                emit(
                    on_progress,
                    ActivityKind::StopVerificationRejected {
                        attempt: rejection.attempt,
                        reason: rejection.reason,
                    },
                );
                continue;
            }
            if ctx.verify_before_stop && plan.is_some() {
                notices.extend(verifier.unverified_notice());
            }
            finished = true;
            break;
        }
        let mut results = Vec::new();
        messages.push(Message::user_blocks(Vec::new()));
        let mut next = 0;
        while next < calls.len() {
            let batch = concurrent_batch_len(ctx, &calls[next..]);
            if batch > 1 && !ctx.control.is_cancelled() {
                let batch_calls = &calls[next..next + batch];
                next += batch;
                for (id, name, input) in batch_calls {
                    emit(
                        on_progress,
                        ActivityKind::ToolStarted {
                            call_id: id.clone(),
                            name: name.clone(),
                            input_summary: summarize_tool_input(name, input),
                        },
                    );
                    on_progress(AgentProgress::ToolCallStarted { name: name.clone() });
                }
                // Every intent is saved before any of them starts.
                let outcomes = batch_calls
                    .iter()
                    .map(|(id, name, _)| {
                        checkpoint(
                            messages,
                            serde_json::json!({"type":"tool_started","round":round+1,"attempt":1,"tool_call_id":id,"tool":name,"authorization":"subagent-tools-only","concurrent":true}),
                        )
                        .err()
                        .map(|e| {
                            Err(ToolError::Message(format!(
                                "Could not persist execution intent; tool was not started: {e}"
                            )))
                        })
                    })
                    .collect::<Vec<_>>();
                let shared = std::sync::Mutex::new(&mut *on_progress);
                let shared = &shared;
                let mut runs = batch_calls
                    .iter()
                    .zip(&outcomes)
                    .enumerate()
                    .filter(|(_, (_, outcome))| outcome.is_none())
                    .map(|(index, ((id, name, input), _))| {
                        let run: Pin<Box<dyn Future<Output = _> + Send + '_>> =
                            Box::pin(async move {
                                let started = Instant::now();
                                let mut forward = |event: AgentProgress| {
                                    let mut on_progress =
                                        shared.lock().unwrap_or_else(|e| e.into_inner());
                                    (*on_progress)(event);
                                };
                                let report = run_subagent(ctx, id, input, &mut forward).await;
                                // Shown as each one ends, not when the batch does.
                                let (is_error, content) = match &report {
                                    Ok(content) => (false, content.clone()),
                                    Err(err) => (true, err.to_string()),
                                };
                                forward(AgentProgress::ToolCallFinished {
                                    name: name.clone(),
                                    is_error,
                                });
                                forward(AgentProgress::Activity(clock.event(
                                    round_number,
                                    ActivityKind::ToolFinished {
                                        call_id: id.clone(),
                                        name: name.clone(),
                                        is_error,
                                        elapsed_ms: elapsed_ms(started),
                                        summary: summarize_tool_result(&content),
                                        truncated: exceeds_result_limit(&content),
                                    },
                                )));
                                (index, report)
                            });
                        run
                    })
                    .collect::<Vec<_>>();
                // Each result is saved as its call ends, so a crash keeps the
                // reports already in. It goes where call order puts it; a
                // restart fills the gaps of calls still running.
                let first = results.len();
                let mut placed = Vec::new();
                let mut saved = Ok(());
                let mut not_started = outcomes
                    .into_iter()
                    .enumerate()
                    .filter_map(|(index, outcome)| Some((index, outcome?)));
                loop {
                    let (index, outcome) = match not_started.next() {
                        Some(call) => call,
                        None if runs.is_empty() => break,
                        None => next_finished(&mut runs).await,
                    };
                    let (id, name, _) = &batch_calls[index];
                    let result = match outcome {
                        Ok(content) => ContentBlock::ToolResult {
                            tool_use_id: id.clone(),
                            content: content.into(),
                            is_error: None,
                        },
                        Err(err) => tool_error(id.clone(), err),
                    };
                    let failed = matches!(
                        result,
                        ContentBlock::ToolResult {
                            is_error: Some(true),
                            ..
                        }
                    );
                    let slot = placed.partition_point(|&earlier| earlier < index);
                    placed.insert(slot, index);
                    results.insert(first + slot, bounded(result));
                    set_round_results(messages, &results);
                    // The other children still run to the end before a
                    // failed save ends the turn.
                    saved = saved.and(checkpoint(messages,serde_json::json!({"type":"tool_finished","round":round+1,"attempt":1,"tool_call_id":id,"tool":name,"is_error":failed,"result_index":first+index})));
                }
                drop(runs);
                // The conversation lists the calls in call order, as a
                // restart rebuilds it.
                for ((_, name, input), result) in batch_calls.iter().zip(&results[first..]) {
                    if let ContentBlock::ToolResult {
                        content, is_error, ..
                    } = result
                    {
                        on_progress(AgentProgress::ToolCallRecorded(
                            crate::transcript::tool_entry(
                                name,
                                input,
                                Some((content, *is_error == Some(true))),
                                false,
                            )
                            .with_images(content.images()),
                        ));
                    }
                }
                saved.map_err(|e|std::io::Error::other(format!("Tool finished but its result could not be saved; outcome may be unknown after restart: {e}")))?;
                continue;
            }
            let (id, name, input) = calls[next].clone();
            next += 1;
            let call_id = id.clone();
            let tool_name = name.clone();
            let tool_started = Instant::now();
            emit(
                on_progress,
                ActivityKind::ToolStarted {
                    call_id: id.clone(),
                    name: name.clone(),
                    input_summary: summarize_tool_input(&name, &input),
                },
            );
            let mut approval_started = None;
            let mut approved = false;
            let mut streams_cut = false;
            let mut tool_progress = |event: AgentProgress| {
                let kind = match &event {
                    AgentProgress::ApprovalRequested { tool, .. } => {
                        approval_started = Some(Instant::now());
                        Some(ActivityKind::ApprovalWaiting {
                            call_id: call_id.clone(),
                            tool: tool.clone(),
                        })
                    }
                    AgentProgress::ApprovalResolved {
                        approved: allowed, ..
                    } => {
                        approved |= *allowed;
                        Some(ActivityKind::ApprovalResolved {
                            call_id: call_id.clone(),
                            approved: *allowed,
                            waited_ms: approval_started.take().map_or(0, elapsed_ms),
                        })
                    }
                    AgentProgress::CommandFinished { truncated, .. } => {
                        streams_cut |= *truncated;
                        None
                    }
                    AgentProgress::CommandOutput {
                        stdout_bytes,
                        stderr_bytes,
                    } => Some(ActivityKind::CommandOutput {
                        call_id: call_id.clone(),
                        stdout_bytes: *stdout_bytes,
                        stderr_bytes: *stderr_bytes,
                    }),
                    _ => None,
                };
                on_progress(event);
                if let Some(kind) = kind {
                    on_progress(AgentProgress::Activity(clock.event(round_number, kind)));
                }
            };
            let offered = ctx.tools.iter().any(|tool| tool.name() == name);
            let invalid = invalid_inputs.iter().find(|(invalid, _)| *invalid == id);
            let mut plan_view = None;
            // Only the main agent's turn, the one with a plan, is checked
            // before it stops.
            let mut command_run = (name == "run_command" && plan.is_some())
                .then(|| crate::agent::verify::CommandRun::new(&input));
            let result = if ctx.control.is_cancelled() {
                ContentBlock::ToolResult {
                    tool_use_id: id,
                    content: "Cancelled before execution; no side effects".into(),
                    is_error: Some(true),
                }
            } else if let Some((_, error)) = invalid {
                // Never run a call whose arguments did not parse.
                tool_error(
                    id,
                    ToolError::Message(format!(
                        "The arguments of this {name} call were not valid JSON ({error}); nothing ran. Send the call again with complete arguments."
                    )),
                )
            } else if !offered {
                // A model may name a tool it was not given, such as a
                // subagent asking for one outside its type.
                tool_error(id, ToolError::UnsupportedTool(name.clone()))
            } else if name == PLAN_TOOL_NAME {
                // No approval and no intent checkpoint: the call changes
                // nothing outside the conversation, and its result is the
                // record the plan is replayed from.
                tool_progress(AgentProgress::ToolCallStarted { name: name.clone() });
                let outcome = match plan.as_deref_mut() {
                    Some(ledger) => ledger.record(&input),
                    None => Err(ToolError::UnsupportedTool(name.clone())),
                };
                tool_progress(AgentProgress::ToolCallFinished {
                    name: name.clone(),
                    is_error: outcome.is_err(),
                });
                match outcome {
                    Ok(recorded) => {
                        plan_view = Some(recorded.view);
                        ContentBlock::ToolResult {
                            tool_use_id: id,
                            content: recorded.receipt.into(),
                            is_error: None,
                        }
                    }
                    Err(err) => tool_error(id, err),
                }
            } else if name == crate::tools::web_search::WEB_SEARCH_TOOL_NAME {
                // No side effect in the workspace; the user opted in to the
                // query leaving the machine when turning the tool on.
                tool_progress(AgentProgress::ToolCallStarted { name: name.clone() });
                let outcome = match ctx.web_search {
                    Some(search) => search.run(ctx.client, ctx.control, &input).await,
                    None => Err(ToolError::UnsupportedTool(name.clone())),
                };
                tool_progress(AgentProgress::ToolCallFinished {
                    name: name.clone(),
                    is_error: outcome.is_err(),
                });
                match outcome {
                    Ok(content) => ContentBlock::ToolResult {
                        tool_use_id: id,
                        content: content.into(),
                        is_error: None,
                    },
                    Err(err) => tool_error(id, err),
                }
            } else if name == AGENT_TOOL_NAME {
                tool_progress(AgentProgress::ToolCallStarted { name: name.clone() });
                let started = checkpoint(
                    messages,
                    serde_json::json!({"type":"tool_started","round":round+1,"attempt":1,"tool_call_id":id,"tool":name,"authorization":"subagent-tools-only"}),
                );
                let report = match started {
                    Err(e) => Err(ToolError::Message(format!(
                        "Could not persist execution intent; tool was not started: {e}"
                    ))),
                    Ok(()) => run_subagent(ctx, &id, &input, &mut tool_progress).await,
                };
                tool_progress(AgentProgress::ToolCallFinished {
                    name: name.clone(),
                    is_error: report.is_err(),
                });
                match report {
                    Ok(content) => ContentBlock::ToolResult {
                        tool_use_id: id,
                        content: content.into(),
                        is_error: None,
                    },
                    Err(err) => tool_error(id, err),
                }
            } else {
                run_tool_call_on_blocking_thread(
                    ToolCall {
                        workspace_root: ctx.workspace_root,
                        tool_use_id: &id,
                        name: &name,
                        input: &input,
                        control: ctx.control,
                        settings: ctx.settings,
                        edit_origin: ctx.edit_origin,
                        mcp: ctx.mcp,
                        images: images.as_ref(),
                        desktop: ctx.desktop,
                        browser: ctx.browser,
                    },
                    &mut tool_progress,
                    &mut |authorization| {
                        // The input is already in the message; the event
                        // records only what decided the call.
                        checkpoint(
                            messages,
                            serde_json::json!({"type":"tool_started","round":round+1,"attempt":1,"tool_call_id":id,"tool":name,"authorization":authorization}),
                        )?;
                        if let Some(run) = &mut command_run {
                            run.start(ctx.workspace_root);
                        }
                        Ok(())
                    },
                )
                .await
            };
            let failed = matches!(
                result,
                ContentBlock::ToolResult {
                    is_error: Some(true),
                    ..
                }
            );
            match command_run {
                Some(run) => verifier.observe_command(run, ctx.workspace_root, failed),
                None => verifier.observe_tool_call(&tool_name, &input, failed, ctx.subagents),
            }
            if !failed
                && tool_name == crate::browser::BROWSER_TOOL_NAME
                && crate::browser::looks_at_a_page(&input)
                && let Some(browser) = ctx.browser
            {
                verifier.observe_page(|path| browser.has_shown(&ctx.workspace_root.join(path)));
            }
            if let ContentBlock::ToolResult { content, .. } = &result {
                on_progress(AgentProgress::ToolCallRecorded(
                    crate::transcript::tool_entry(
                        &tool_name,
                        &input,
                        Some((content, failed)),
                        approved,
                    )
                    .with_images(content.images()),
                ));
                emit(
                    on_progress,
                    ActivityKind::ToolFinished {
                        call_id: call_id.clone(),
                        name: tool_name.clone(),
                        is_error: failed,
                        elapsed_ms: elapsed_ms(tool_started),
                        summary: summarize_tool_result(content),
                        truncated: streams_cut || exceeds_result_limit(content),
                    },
                );
            }
            let mut result = bounded(result);
            if !failed && let ContentBlock::ToolResult { content, .. } = &mut result {
                let paths = crate::instructions::touched_paths(&tool_name, &input);
                let (instructions, warnings) =
                    crate::instructions::nested_instructions(ctx.workspace_root, &paths, messages);
                content.push_str(instructions.as_deref().unwrap_or_default());
                for message in warnings {
                    emit(on_progress, ActivityKind::Warning { message });
                }
            }
            results.push(result);
            set_round_results(messages, &results);
            checkpoint(messages,serde_json::json!({"type":"tool_finished","round":round+1,"attempt":1,"tool_call_id":call_id,"tool":tool_name,"is_error":failed,"result_index":results.len()-1})).map_err(|e|std::io::Error::other(format!("Tool finished but its result could not be saved; outcome may be unknown after restart: {e}")))?;
            // Shown only once the result that carries it is saved, so the
            // Timeline never shows a plan the history cannot replay.
            if let Some(plan) = plan_view {
                emit(on_progress, ActivityKind::PlanUpdated { plan });
            }
        }
        if let Some(ledger) = plan.as_deref_mut()
            && let Some((reminder, rounds)) = ledger.round_finished()
            && let Some(ContentBlock::ToolResult { content, .. }) = results.last_mut()
        {
            // Appended to a result that was not sent yet, so no earlier
            // request's prefix changes.
            content.push_str(&reminder);
            set_round_results(messages, &results);
            checkpoint(
                messages,
                serde_json::json!({"type":"plan_reminder","round":round+1}),
            )?;
            emit(on_progress, ActivityKind::PlanNudged { rounds });
        }
        // At the step boundary: every tool of this round has finished and
        // its result is saved, so nothing running is read as a new request.
        // The next round's budget check covers what is added.
        let added = if plan.is_some() && !ctx.control.is_cancelled() {
            ctx.control.take_steering()
        } else {
            Vec::new()
        };
        if !added.is_empty() {
            results.push(ContentBlock::Text {
                text: steering_text(&added),
            });
            set_round_results(messages, &results);
            checkpoint(
                messages,
                serde_json::json!({"type":"user_steered","round":round+1}),
            )?;
            for text in added {
                emit(on_progress, ActivityKind::UserSteered { text });
            }
        }
        if ctx.control.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
    }

    if !finished {
        return Err(AgentError::ToolRoundsExhausted);
    }
    Ok(TurnOutcome {
        assistant_text_chunks,
        last_usage,
        notices,
        estimate_scale,
    })
}

/// How many calls from the start of `calls` can run at once: consecutive
/// new subagents whose types cannot change the workspace, so they never
/// ask for approval or edit the same file, at most
/// `MAX_CONCURRENT_SUBAGENTS` of them; a type with a tool of an MCP server
/// that is not in the read-only sandbox is not one of them. A resumed
/// subagent runs alone.
fn concurrent_batch_len(ctx: &TurnContext<'_>, calls: &[(String, String, Value)]) -> usize {
    calls
        .iter()
        .take_while(|(_, name, input)| {
            name == AGENT_TOOL_NAME
                && ctx.tools.iter().any(|tool| tool.name() == name)
                && input.get("resume").is_none_or(Value::is_null)
                && input
                    .get("agent_type")
                    .and_then(Value::as_str)
                    .and_then(|agent_type| ctx.subagents.find(agent_type))
                    .is_some_and(|kind| {
                        !kind.tools.may_change_workspace(&|server| {
                            ctx.settings.is_sandboxed_mcp_server(server)
                        })
                    })
        })
        .take(MAX_CONCURRENT_SUBAGENTS)
        .count()
}

/// Polls `futures` together on the current task until one finishes, then
/// removes it and returns its output.
async fn next_finished<'a, T>(
    futures: &mut Vec<Pin<Box<dyn Future<Output = T> + Send + 'a>>>,
) -> T {
    std::future::poll_fn(|cx| {
        for index in 0..futures.len() {
            if let Poll::Ready(output) = futures[index].as_mut().poll(cx) {
                drop(futures.swap_remove(index));
                return Poll::Ready(output);
            }
        }
        Poll::Pending
    })
    .await
}

/// The user's words added mid-turn, marked so the model knows they came
/// while it worked and are not a tool's output.
fn steering_text(added: &[String]) -> String {
    format!(
        "{}{}",
        crate::constants::USER_STEERING_PREFIX,
        added.join("\n\n")
    )
}

/// Whether `bounded` will cut `content`.
fn exceeds_result_limit(content: &str) -> bool {
    content.chars().count() > crate::constants::MAX_TOOL_RESULT_CHARACTERS
}

/// One result keeps at most `MAX_TOOL_RESULT_CHARACTERS`, its head and
/// tail, so a single call cannot fill the window.
fn bounded(mut result: ContentBlock) -> ContentBlock {
    if let ContentBlock::ToolResult { content, .. } = &mut result {
        content.elide(
            crate::constants::MAX_TOOL_RESULT_CHARACTERS,
            "from this result",
        );
    }
    result
}

fn tool_error(tool_use_id: String, err: ToolError) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id,
        content: err.to_string().into(),
        is_error: Some(true),
    }
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn validate_protocol(messages: &[Message]) -> Result<(), AgentError> {
    use crate::conversation::{MessageContent, Role};
    let invalid = || {
        std::io::Error::other(
            "Invalid conversation tool-call/result protocol; original history preserved",
        )
    };
    let mut pending = std::collections::HashSet::new();
    for message in messages {
        if matches!(message.role, Role::System) {
            return Err(invalid().into());
        }
        let mut calls = std::collections::HashSet::new();
        let mut results = std::collections::HashSet::new();
        if let MessageContent::Blocks(blocks) = &message.content {
            for block in blocks {
                match block {
                    ContentBlock::ToolUse { id, .. } => {
                        if !matches!(message.role, Role::Assistant) || !calls.insert(id.clone()) {
                            return Err(invalid().into());
                        }
                    }
                    ContentBlock::ToolResult { tool_use_id, .. } => {
                        if !matches!(message.role, Role::User)
                            || !results.insert(tool_use_id.clone())
                        {
                            return Err(invalid().into());
                        }
                    }
                    _ => {}
                }
            }
        }
        if pending != results {
            return Err(invalid().into());
        }
        pending = calls;
    }
    if !pending.is_empty() {
        return Err(invalid().into());
    }
    Ok(())
}

/// Repair a crash between intent and result persistence without guessing whether
/// a side effect happened. This also completes partially recorded tool batches.
pub(crate) fn repair_incomplete_tools(messages: &mut Vec<Message>) -> bool {
    use crate::conversation::{MessageContent, Role};
    let mut repaired = false;
    let mut i = 0;
    while i < messages.len() {
        let ids: Vec<String> = match &messages[i].content {
            MessageContent::Blocks(blocks) if matches!(messages[i].role, Role::Assistant) => blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        if !ids.is_empty() {
            // Only a round's results message holds blocks, words the user
            // added mid-turn among them; a prompt is plain text.
            let has_results = messages.get(i + 1).is_some_and(|m| {
                matches!(m.role, Role::User) && matches!(m.content, MessageContent::Blocks(_))
            });
            if !has_results {
                messages.insert(i + 1, Message::user_blocks(Vec::new()));
                repaired = true;
            }
            // Results go in call order; a concurrent batch saves them as its
            // calls end, leaving gaps for the calls still running.
            if let MessageContent::Blocks(results) = &mut messages[i + 1].content {
                for (index, id) in ids.into_iter().enumerate() {
                    let saved = results[index..].iter().position(|b| matches!(b,ContentBlock::ToolResult{tool_use_id,..} if *tool_use_id==id));
                    let result = match saved {
                        Some(0) => continue,
                        Some(offset) => results.remove(index + offset),
                        None => ContentBlock::ToolResult {tool_use_id:id, content:"Interrupted before result was saved. Outcome unknown; inspect workspace before retrying. Do not automatically repeat this operation.".into(), is_error:Some(true)},
                    };
                    results.insert(index, result);
                    repaired = true;
                }
            }
            i += 1;
        }
        i += 1;
    }
    repaired
}

/// A reply cut at the output limit as the history keeps it before asking
/// the model to continue. Empty text and thinking cut before its signature
/// go, since no wire can send them back. A reply left with no text gets a
/// placeholder, so a wire that leaves thinking out still sends a message.
fn continued_reply(mut blocks: Vec<ContentBlock>) -> Vec<ContentBlock> {
    blocks.retain(|block| match block {
        ContentBlock::Text { text } => !text.is_empty(),
        ContentBlock::Thinking { signature, .. } => !signature.is_empty(),
        _ => true,
    });
    if !blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::Text { .. }))
    {
        blocks.push(ContentBlock::Text {
            text: OUTPUT_LIMIT_PLACEHOLDER.into(),
        });
    }
    blocks
}

pub(crate) fn extract_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::ContentBlock;
    use serde_json::json;

    #[test]
    fn only_consecutive_new_read_only_subagents_are_batched() {
        use crate::agent::subagent::catalog::SubagentCatalog;
        use crate::test_support::{ScriptedProvider, make_temp_dir};
        let workspace = make_temp_dir("batch");
        let provider = ScriptedProvider::new(Vec::new());
        let client = crate::test_support::http_client();
        let tools = crate::agent::tools_for_model();
        let subagents = SubagentCatalog::builtin();
        let control = crate::TaskControl::default();
        let ctx = TurnContext {
            provider: &provider,
            client: &client,
            model: "m",
            system: "s",
            project_instructions: "",
            context_window: None,
            max_tokens: 100,
            estimate_scale: 1.0,
            compaction: (&provider, "m"),
            compact_at_tokens: None,
            compaction_threshold_override: None,
            rounds_done: 0,
            tools: &tools,
            subagents: &subagents,
            control: &control,
            settings: &crate::settings::Settings::default(),
            workspace_root: workspace.path(),
            edit_origin: None,
            session_id: "20261101-000000-0000",
            request_session: "test-request-session",
            clock: ActivityClock::start(0),
            web_search: None,
            mcp: None,
            desktop: None,
            browser: None,
            vision: false,
            verify_before_stop: true,
        };
        let agent = |agent_type: &str| {
            (
                "id".to_string(),
                "agent".to_string(),
                json!({"agent_type": agent_type}),
            )
        };
        let resumed = (
            "id".to_string(),
            "agent".to_string(),
            json!({"agent_type": "explorer", "resume": "x"}),
        );
        let read = (
            "id".to_string(),
            "read_file".to_string(),
            json!({"path": "a"}),
        );

        let explorer = agent("explorer");
        assert_eq!(
            concurrent_batch_len(&ctx, &[explorer.clone(), explorer.clone(), agent("worker")]),
            2
        );
        assert_eq!(
            concurrent_batch_len(&ctx, &[agent("worker"), explorer.clone()]),
            0
        );
        assert_eq!(
            concurrent_batch_len(&ctx, &[explorer.clone(), resumed, explorer.clone()]),
            1
        );
        assert_eq!(
            concurrent_batch_len(&ctx, &[explorer.clone(), read, explorer.clone()]),
            1
        );
        assert_eq!(
            concurrent_batch_len(&ctx, &[agent("unknown"), explorer.clone()]),
            0
        );
        // The rest of a long run waits for the next batch.
        let many = vec![explorer; MAX_CONCURRENT_SUBAGENTS + 2];
        assert_eq!(concurrent_batch_len(&ctx, &many), MAX_CONCURRENT_SUBAGENTS);
    }

    #[test]
    fn extract_text_ignores_non_text_blocks() {
        let blocks = vec![
            ContentBlock::Text {
                text: "first".to_string(),
            },
            ContentBlock::ToolUse {
                id: "t1".to_string(),
                name: "read_file".to_string(),
                input: json!({"path": "ignored.txt"}),
            },
            ContentBlock::Text {
                text: "second".to_string(),
            },
        ];

        let text = extract_text(&blocks);

        assert_eq!(text, "first\nsecond");
    }

    #[test]
    fn a_cut_reply_keeps_only_blocks_a_wire_can_send_back() {
        let thinking = |signature: &str| ContentBlock::Thinking {
            thinking: "t".into(),
            signature: signature.into(),
        };
        let text = |text: &str| ContentBlock::Text { text: text.into() };
        let placeholder = text(OUTPUT_LIMIT_PLACEHOLDER);
        // Thinking cut before its signature, and an empty text block.
        assert_eq!(
            continued_reply(vec![thinking("sig"), thinking(""), text("")]),
            [thinking("sig"), placeholder.clone()]
        );
        assert_eq!(continued_reply(Vec::new()), [placeholder]);
        assert_eq!(
            continued_reply(vec![thinking("sig"), text("partial")]),
            [thinking("sig"), text("partial")]
        );
    }

    mod properties {
        use super::super::*;
        use crate::conversation::{ContentBlock, Message, MessageContent};
        use proptest::prelude::*;
        use serde_json::json;

        /// One turn of a valid conversation: the request, the reply with
        /// its tool calls, and their results in call order.
        fn turn(index: usize, calls: usize) -> Vec<Message> {
            let ids = (0..calls)
                .map(|call| format!("t{index}-{call}"))
                .collect::<Vec<_>>();
            let mut reply = vec![ContentBlock::Text {
                text: format!("reply {index}"),
            }];
            reply.extend(ids.iter().map(|id| ContentBlock::ToolUse {
                id: id.clone(),
                name: "read_file".into(),
                input: json!({"path": id}),
            }));
            let mut messages = vec![
                Message::user_text(format!("request {index}")),
                Message::assistant_blocks(reply),
            ];
            if calls > 0 {
                messages.push(Message::user_blocks(
                    ids.iter()
                        .map(|id| ContentBlock::ToolResult {
                            tool_use_id: id.clone(),
                            content: format!("result of {id}").into(),
                            is_error: None,
                        })
                        .collect(),
                ));
            }
            messages
        }

        /// A conversation cut off by a crash: complete turns, then a last
        /// turn whose results were saved only in part, in any order, or
        /// not at all, as a concurrent batch saves them when each call ends.
        fn crashed_conversation() -> impl Strategy<Value = Vec<Message>> {
            (prop::collection::vec(0..3usize, 0..3), 1..4usize).prop_flat_map(
                |(complete, calls)| {
                    let mut messages = complete
                        .iter()
                        .enumerate()
                        .flat_map(|(index, calls)| turn(index, *calls))
                        .collect::<Vec<_>>();
                    let mut last = turn(complete.len(), calls);
                    let MessageContent::Blocks(results) = last.pop().unwrap().content else {
                        unreachable!()
                    };
                    messages.extend(last);
                    (
                        Just(messages),
                        Just(results).prop_shuffle(),
                        0..=calls,
                        any::<bool>(),
                    )
                        .prop_map(
                            |(mut messages, mut results, saved, any_saved)| {
                                results.truncate(saved);
                                if any_saved {
                                    messages.push(Message::user_blocks(results));
                                }
                                messages
                            },
                        )
                },
            )
        }

        fn json(messages: &[Message]) -> serde_json::Value {
            serde_json::to_value(messages).unwrap()
        }

        fn results(messages: &[Message]) -> Vec<ContentBlock> {
            messages
                .iter()
                .filter_map(|message| match &message.content {
                    MessageContent::Blocks(blocks) => Some(blocks),
                    MessageContent::Text(_) => None,
                })
                .flatten()
                .filter(|block| matches!(block, ContentBlock::ToolResult { .. }))
                .cloned()
                .collect()
        }

        proptest! {
            /// After a crash the history must again be one the provider accepts, every call answered once.
            #[test]
            fn repair_restores_a_valid_protocol(messages in crashed_conversation()) {
                let mut repaired = messages.clone();
                repair_incomplete_tools(&mut repaired);
                prop_assert!(validate_protocol(&repaired).is_ok(), "{:#}", json(&repaired));
            }

            /// Restoring twice, as `-c` after a second crash does, must not change the history again.
            #[test]
            fn repair_is_idempotent(messages in crashed_conversation()) {
                let mut once = messages;
                repair_incomplete_tools(&mut once);
                let mut twice = once.clone();
                prop_assert!(!repair_incomplete_tools(&mut twice));
                prop_assert_eq!(json(&twice), json(&once));
            }

            /// Repair keeps every saved result word for word and marks each missing one unknown, never as a success.
            #[test]
            fn repair_keeps_saved_results_and_never_claims_success(messages in crashed_conversation()) {
                let saved = results(&messages);
                let mut repaired = messages;
                repair_incomplete_tools(&mut repaired);
                let after = results(&repaired);
                for result in &saved {
                    prop_assert!(after.contains(result), "{result:?} was lost");
                }
                for result in after.iter().filter(|result| !saved.contains(result)) {
                    let ContentBlock::ToolResult { content, is_error, .. } = result else { unreachable!() };
                    prop_assert_eq!(*is_error, Some(true));
                    prop_assert!(content.contains("Outcome unknown"), "{content}");
                }
            }

            /// A history with nothing missing is left exactly as it is.
            #[test]
            fn repair_leaves_a_complete_history_alone(complete in prop::collection::vec(0..3usize, 0..4)) {
                let messages = complete.iter().enumerate().flat_map(|(index, calls)| turn(index, *calls)).collect::<Vec<_>>();
                let mut repaired = messages.clone();
                prop_assert!(!repair_incomplete_tools(&mut repaired));
                prop_assert_eq!(json(&repaired), json(&messages));
            }
        }
    }
}
