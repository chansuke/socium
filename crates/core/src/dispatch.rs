//! Runs one tool call the model asked for: through the approval gate, the
//! caller's checkpoint, and then the tool. It sits above `tools` and
//! `approval` so that neither needs the other's decisions.
use crate::conversation::{ContentBlock, ToolContent};
use crate::progress::AgentProgress;
use crate::tool_error::ToolError;
use serde_json::Value;
use std::path::Path;

/// One tool call the model asked for, with what it runs against.
#[derive(Clone, Copy)]
pub(crate) struct ToolCall<'a> {
    pub(crate) workspace_root: &'a Path,
    pub(crate) tool_use_id: &'a str,
    pub(crate) name: &'a str,
    pub(crate) input: &'a Value,
    pub(crate) control: &'a crate::TaskControl,
    pub(crate) settings: &'a crate::settings::Settings,
    pub(crate) edit_origin: Option<&'a crate::tools::edit_history::EditOrigin>,
    /// The MCP servers whose tools the model was offered.
    pub(crate) mcp: Option<&'a std::sync::Arc<crate::mcp::McpRegistry>>,
    /// Where images a tool returns are kept; `None` for a model that reads
    /// none.
    pub(crate) images: Option<&'a crate::images::ImageStore>,
    /// Desktop control, when the user turned it on.
    pub(crate) desktop: Option<&'a std::sync::Arc<crate::desktop::DesktopControl>>,
    /// The browser tools, when the settings enable them.
    pub(crate) browser: Option<&'a std::sync::Arc<crate::browser::BrowserControl>>,
}

/// Most images of one result that the model is shown.
const MAX_RESULT_IMAGES: usize = 8;

/// What an MCP tool returned as a tool result: its images are saved in
/// `store`, and a line of text stands where each one was.
fn mcp_content(
    output: crate::mcp::McpOutput,
    store: Option<&crate::images::ImageStore>,
) -> ToolContent {
    let mut images = Vec::new();
    let text = output.into_text(|source| {
        let store = store.ok_or("this model does not read images")?;
        if images.len() == MAX_RESULT_IMAGES {
            return Err(format!("only {MAX_RESULT_IMAGES} are shown per result"));
        }
        let image = store.save(&source?)?;
        let shown = format!(
            "[image {}: {}x{}]",
            images.len() + 1,
            image.width,
            image.height
        );
        images.push(image);
        Ok(shown)
    });
    ToolContent::with_images(text, images)
}

pub(crate) fn run_tool_call_checkpointed<F>(
    call: ToolCall<'_>,
    on_progress: &mut F,
    before_execute: &mut dyn FnMut(&str) -> std::io::Result<()>,
) -> ContentBlock
where
    F: FnMut(AgentProgress),
{
    let ToolCall {
        workspace_root,
        tool_use_id,
        name,
        input,
        control,
        settings,
        edit_origin,
        mcp,
        images,
        desktop,
        browser,
    } = call;
    on_progress(AgentProgress::ToolCallStarted {
        name: name.to_string(),
    });
    let result = (|| -> Result<ToolContent, ToolError> {
        if control.is_cancelled() {
            return Err("Cancelled before execution".into());
        }
        if crate::desktop::is_desktop_tool(name) {
            let (Some(desktop), Some(images)) = (desktop, images) else {
                return Err(ToolError::UnsupportedTool(name.into()));
            };
            // Which application a click reaches is known only when it is
            // made, so desktop control asks by itself, in every mode.
            before_execute(crate::constants::APPROVED_PER_APPLICATION).map_err(|e| {
                format!("Could not persist execution intent; tool was not started: {e}")
            })?;
            let call = crate::desktop::DesktopCall {
                workspace_root,
                tool_use_id,
                input,
                control,
                images,
            };
            return desktop.run(name, call, on_progress);
        }
        if crate::browser::is_browser_tool(name) {
            let browser = browser.ok_or_else(|| ToolError::UnsupportedTool(name.into()))?;
            // Pages of the workspace and of this machine reach nothing else,
            // so they do not ask. Which site of the web a page goes to is
            // known only while it runs, so the browser asks by itself, in
            // every mode (ADR 27).
            let authorization = if browser.web_profile().is_some() {
                crate::constants::APPROVED_PER_SITE
            } else {
                crate::constants::ALLOWED_BY_POLICY
            };
            before_execute(authorization).map_err(|e| {
                format!("Could not persist execution intent; tool was not started: {e}")
            })?;
            return browser.run(
                name,
                crate::browser::BrowserCall {
                    workspace_root,
                    tool_use_id,
                    input,
                    control,
                    images,
                    sensitive: &settings.approval.sensitive,
                },
                on_progress,
            );
        }
        let granted = |grant: &crate::access::Grant| control.is_granted(grant);
        let mcp_target = mcp.and_then(|registry| registry.target(name));
        let gate = match &mcp_target {
            Some(target) => {
                crate::approval::mcp_gate(name, target, settings.approval.mode, &granted)
            }
            None => crate::approval::gate(name, input, workspace_root, settings, &granted)?,
        };
        let mut authorization = crate::constants::WORKSPACE_FILE_POLICY;
        let restrictions = match gate {
            crate::approval::Gate::Deny(reason) => return Err(reason.into()),
            crate::approval::Gate::Run(restrictions) => {
                if settings.approval.mode == crate::settings::ApprovalMode::Bypass {
                    authorization = crate::constants::APPROVALS_SKIPPED;
                } else if restrictions.is_some() || mcp_target.is_some() {
                    authorization = crate::constants::ALLOWED_BY_POLICY;
                }
                restrictions
            }
            crate::approval::Gate::Ask(ask) => {
                let permissions = match (name, &mcp_target) {
                    (_, Some(target)) => crate::approval::mcp_permissions(target),
                    ("git_commit", None) => {
                        "Linux sandbox: workspace and Git metadata writable; agent state hidden; network denied".into()
                    }
                    ("run_command", None) => {
                        "Linux sandbox: workspace writable; existing Git metadata read-only; agent state hidden; network denied".into()
                    }
                    _ => "Socium's file tools inside the workspace; nothing runs".into(),
                };
                let request = serde_json::json!({"workspace":workspace_root,"tool_call_id":tool_use_id,"arguments":input,"review":ask.review,"permissions":permissions,"reason":ask.reason});
                if !control.is_interactive() {
                    // Commits and memory notes: no rule or grant covers them.
                    if mcp_target.is_none() && name != "run_command" && ask.grant.is_none() {
                        return Err(format!(
                            "Needs approval, but no one can answer here: {} No setting allows it; run it from the TUI.",
                            ask.reason
                        )
                        .into());
                    }
                    let rule = match &mcp_target {
                        Some(target) => format!(
                            "by adding \"{}\" to allow under [mcp.servers.{}]",
                            target.remote, target.server
                        ),
                        None => "with an approval rule".into(),
                    };
                    return Err(format!(
                        "Needs approval, but no one can answer here: {} Allow it {rule} in Socium's config.toml, or run it from the TUI.",
                        ask.reason
                    )
                    .into());
                }
                if !control.approve(name, &request, ask.grant, on_progress) {
                    return Err("Denied by the user. Do not retry the same call; ask the user how to proceed if it is needed.".into());
                }
                if let Some(review) = &ask.review
                    && name == "git_commit"
                    && crate::tools::git::commit_review(workspace_root, input)? != *review
                {
                    return Err(
                        "Repository changed during approval; commit refused, request a new review"
                            .into(),
                    );
                }
                if let Some(review) = &ask.review
                    && name != "git_commit"
                    && crate::approval::edit_review(name, input, workspace_root) != *review
                {
                    return Err(
                        "The file changed during approval; edit refused, request it again".into(),
                    );
                }
                authorization = crate::constants::HUMAN_APPROVED;
                None
            }
        };
        before_execute(authorization).map_err(|e| {
            format!("Could not persist execution intent; tool was not started: {e}")
        })?;
        if control.is_cancelled() {
            return Err("Cancelled before execution; no side effects".into());
        }
        match crate::tools::builtin(name) {
            Some(tool) => tool
                .run(
                    &crate::tools::ToolContext {
                        workspace_root,
                        control,
                        settings,
                        restrictions: restrictions.as_ref(),
                        edit_origin,
                    },
                    input,
                    on_progress,
                )
                .map(ToolContent::from),
            None => mcp
                .and_then(|registry| registry.call(name, input, control))
                .unwrap_or_else(|| Err(ToolError::UnsupportedTool(name.into())))
                .map(|output| mcp_content(output, images)),
        }
    })();
    // A list of actions that stopped part way is an error with pictures.
    let is_error = result
        .as_ref()
        .map_or(true, |content| content.completed().is_some());
    on_progress(AgentProgress::ToolCallFinished {
        name: name.to_string(),
        is_error,
    });

    match result {
        Ok(content) => ContentBlock::ToolResult {
            tool_use_id: tool_use_id.to_string(),
            content,
            is_error: is_error.then_some(true),
        },
        Err(err) => ContentBlock::ToolResult {
            tool_use_id: tool_use_id.to_string(),
            content: err.to_string().into(),
            is_error: Some(true),
        },
    }
}

/// [`run_tool_call_checkpointed`] on a blocking thread, so the runtime keeps
/// polling everything else, such as the other subagents of a batch, while
/// the tool works. `on_progress` and `before_execute` still run on the
/// awaiting task, in the order the call makes them.
pub(crate) async fn run_tool_call_on_blocking_thread(
    call: ToolCall<'_>,
    on_progress: &mut (dyn FnMut(AgentProgress) + Send),
    before_execute: &mut (dyn FnMut(&str) -> std::io::Result<()> + Send),
) -> ContentBlock {
    enum Relayed {
        Progress(AgentProgress),
        BeforeExecute(String, tokio::sync::oneshot::Sender<std::io::Result<()>>),
    }
    let (relay, mut relayed) = tokio::sync::mpsc::unbounded_channel();
    let (root, id, name, input) = (
        call.workspace_root.to_path_buf(),
        call.tool_use_id.to_string(),
        call.name.to_string(),
        call.input.clone(),
    );
    let (control, settings, edit_origin, mcp, images, desktop, browser) = (
        call.control.clone(),
        call.settings.clone(),
        call.edit_origin.cloned(),
        call.mcp.cloned(),
        call.images.cloned(),
        call.desktop.cloned(),
        call.browser.cloned(),
    );
    let call = tokio::task::spawn_blocking(move || {
        let stopped = || std::io::Error::other("the turn stopped waiting for this call");
        run_tool_call_checkpointed(
            ToolCall {
                workspace_root: &root,
                tool_use_id: &id,
                name: &name,
                input: &input,
                control: &control,
                settings: &settings,
                edit_origin: edit_origin.as_ref(),
                mcp: mcp.as_ref(),
                images: images.as_ref(),
                desktop: desktop.as_ref(),
                browser: browser.as_ref(),
            },
            &mut |event| {
                let _ = relay.send(Relayed::Progress(event));
            },
            &mut |authorization| {
                let (reply, answer) = tokio::sync::oneshot::channel();
                relay
                    .send(Relayed::BeforeExecute(authorization.to_string(), reply))
                    .map_err(|_| stopped())?;
                answer.blocking_recv().map_err(|_| stopped())?
            },
        )
    });
    while let Some(relayed) = relayed.recv().await {
        match relayed {
            Relayed::Progress(event) => on_progress(event),
            Relayed::BeforeExecute(authorization, reply) => {
                let _ = reply.send(before_execute(&authorization));
            }
        }
    }
    call.await
        .unwrap_or_else(|err| std::panic::resume_unwind(err.into_panic()))
}
