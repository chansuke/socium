pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
// Thinking cannot be turned off on the default model and counts toward
// max_tokens, so leave room for it as well as the visible answer.
pub const DEFAULT_MAX_TOKENS: u32 = 64_000;
pub const MAX_READ_FILE_BYTES: usize = 200 * 1024;
/// Lines `read_file` returns when no limit is given.
pub const READ_FILE_DEFAULT_LINES: usize = 2_000;
/// Characters one `read_file` or `view` result holds; the rest is read
/// with the next offset.
pub const MAX_READ_OUTPUT_CHARACTERS: usize = 80_000;
/// A longer line (minified code, data) is cut in read and search results.
pub const MAX_LINE_CHARACTERS: usize = 2_000;
/// Diff lines an edit result shows; the change itself is never cut.
pub const MAX_EDIT_DIFF_LINES: usize = 80;
/// A backstop for a model that never stops calling tools, not a budget for
/// the work: a turn that reaches it fails, so it is far above what long
/// tasks need.
pub const MAX_TOOL_ROUNDS: usize = 200;
/// Replies in a row cut at the output limit with no tool call that the
/// turn asks the model to continue. Each one may cost a full output
/// limit, so the bound matches the re-asks after a broken reply.
pub const MAX_OUTPUT_LIMIT_CONTINUATIONS: usize = 3;
/// Sent as the user after a reply cut at the output limit.
pub const OUTPUT_LIMIT_CONTINUATION_PROMPT: &str = "Your reply stopped at the output token limit. Continue from where it stopped without repeating it; to write a long file, call a tool in smaller pieces.";
/// The text of a cut reply that had none of its own, so no wire is sent an
/// empty assistant message once it leaves thinking out.
pub const OUTPUT_LIMIT_PLACEHOLDER: &str = "(stopped at the output limit)";
pub const MAX_LIST_ENTRIES: usize = 1000;
pub const DEFAULT_SEARCH_RESULTS: usize = 50;
pub const MAX_SEARCH_RESULTS: usize = 200;
pub const MAX_SEARCH_LINE_CHARACTERS: usize = 500;
pub const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 30_000;
pub const MAX_COMMAND_OUTPUT_CHARACTERS: usize = 20_000;
/// A command's stdout and stderr are each saved in full up to this size
/// under `.socium/outputs`, where `read_file` reads them back.
pub const MAX_COMMAND_ARTIFACT_BYTES: u64 = 8 * 1024 * 1024;
/// Commands whose saved output is kept; older ones are deleted when a new
/// command starts.
pub const MAX_KEPT_COMMAND_OUTPUTS: usize = 100;
/// Desktop control: a list of actions on the screen.
pub(crate) const COMPUTER_TOOL_NAME: &str = "computer";
/// A list of actions on web pages.
pub(crate) const BROWSER_TOOL_NAME: &str = "browser";
/// Which directory of the workspace those pages come from.
pub(crate) const BROWSER_FILES_TOOL_NAME: &str = "browser_files";
pub const TEXT_EDITOR_TOOL_NAME: &str = "str_replace_based_edit_tool";
// Keep this aligned with Anthropic text editor tool output limits.
pub const MAX_TEXT_EDITOR_VIEW_CHARACTERS: usize = 50_000;
pub const MAX_TEXT_EDITOR_VIEW_READ_BYTES: usize = 4 * 1024 * 1024;
pub const STATE_DIR_NAME: &str = ".socium";
pub const CONVERSATION_STATE_FILE_NAME: &str = "conversation.json";
pub const DEFAULT_CONTEXT_WINDOW_TOKENS: u32 = 200_000;
pub const TARGET_RECENT_CONTEXT_MESSAGES: usize = 24;
/// One tool result is cut to its head and tail beyond this, so a single
/// call cannot fill the window.
pub const MAX_TOOL_RESULT_CHARACTERS: usize = 100_000;
/// A result shrunk to fit the window keeps at least this much.
pub const MIN_SHRUNK_TOOL_RESULT_CHARACTERS: usize = 2_000;
pub const MAX_SUMMARY_LINES: usize = 24;
pub const MAX_SUMMARY_LINE_CHARACTERS: usize = 240;
pub const MAX_SUMMARY_CHARACTERS: usize = 4_000;
// Compaction: summarize old conversation with a cheap dedicated model so
// long sessions stop resending their full history on every call.
// Auto-compaction fires, before a turn or between its rounds, when the
// prompt size reaches the model's compact_at_tokens, DEFAULT_COMPACT_AT_TOKENS, or
// COMPACTION_TRIGGER_RATIO of the input budget, whichever is lowest
// (override with the COMPACTION_TOKEN_THRESHOLD env var). Up to
// COMPACTION_RETAIN_RECENT_MESSAGES of the newest messages are kept
// verbatim, as long as they fit in COMPACTION_RETAIN_RECENT_TOKENS;
// TARGET_RECENT_CONTEXT_MESSAGES is the emergency budget-based trimming
// path for uncompacted overflow.
pub const COMPACTION_TRIGGER_RATIO: f32 = 0.8;
/// Long prompts cost more per round and the model attends to them less
/// well, so a 1M window is not filled before compacting.
pub const DEFAULT_COMPACT_AT_TOKENS: u32 = 200_000;
pub const COMPACTION_RETAIN_RECENT_MESSAGES: usize = 16;
pub const COMPACTION_RETAIN_RECENT_TOKENS: u32 = 20_000;
pub const DEFAULT_COMPACTION_MODEL: &str = "claude-haiku-5-5";
// Room for the summary and the compaction model's own thinking, which
// counts toward the limit.
pub const COMPACTION_MAX_OUTPUT_TOKENS: u32 = 8_000;
pub const COMPACTION_SOURCE_MESSAGE_MAX_CHARACTERS: usize = 600;
/// User messages carry requirements, so they go to the compaction model
/// nearly whole.
pub const COMPACTION_USER_MESSAGE_MAX_CHARACTERS: usize = 8_000;
/// The whole transcript sent for compaction; the middle goes first.
pub const COMPACTION_TRANSCRIPT_MAX_CHARACTERS: usize = 400_000;
/// Estimated tokens of conversation before its first background summary for
/// the next session, and of new conversation before each update.
pub const SESSION_SUMMARY_START_TOKENS: u32 = 10_000;
pub const SESSION_SUMMARY_UPDATE_TOKENS: u32 = 5_000;
/// How much of that summary the next session's prompt takes.
pub const MAX_SESSION_SUMMARY_CHARACTERS: usize = 16_000;
/// A request kept word for word beside the summary: the first one, and the
/// latest one it covers.
pub const MAX_KEPT_REQUEST_CHARACTERS: usize = 8_000;
pub const COMPACTION_SYSTEM_PROMPT: &str = "You compact the conversation history of Socium, a coding agent. You receive the transcript of an agent session, possibly preceded by a summary of even earlier conversation in <previous_summary>. Merge everything into one summary with exactly these six sections:\n1. User request\n2. Files touched (use path:line where known)\n3. Decisions\n4. Errors and unresolved issues\n5. Verification: each check that was run with its result, and each check that is still to run\n6. Immediate next step\nThe transcript is newer than the previous summary: when it changes or corrects a requirement, decision or path, keep only the newer one. Keep each unresolved issue from the previous summary unless the transcript shows it resolved. Call a check passed only when the transcript shows it passing; a failing, cut off or never-run check stays open. Be specific and concise. Preserve exact file paths, command names, identifiers, and error messages. Output only the six numbered sections, with no preamble and no commentary.";

pub const DEFAULT_SYSTEM_PROMPT: &str = "You are Socium, a coding agent working inside the user's current workspace. Be concise and concrete.

Code: read files before you change them. Read and view results number every line, so cite code as path:line (for example src/main.rs:42) whenever you discuss a function, edit, bug, or search result. Edit with apply_patch or the text editor; each edit result shows its diff. Keep the user's uncommitted changes, and never undo work you did not make.

Verifying: after a change, run the project's build or tests with run_command when you can, and say what you ran, what passed, and what you could not verify.

Batching: every response waits for the model, so put calls that do not need each other's results in one response. Read the files you need together, and send the command that checks an edit in the same response as the edit. Calls run in the order you send them.

Scratch files: put temporary probes and benchmarks in .socium/scratch/ (writable, outside the repo, need not be deleted; never remove the .socium/scratch directory itself, and pass PYTHONPATH=. when running Python scripts there). Remove any temporary files created outside it when done.

Planning: for work with several steps, record the steps with update_plan before you start, keep one task active, and update the plan at each checkpoint with a short note on the result. The user follows the plan in the Timeline view. Subagents cannot see or change it: name the task in the agent prompt and record the result yourself. Before your final answer on planned work, bring the plan up to date: mark finished tasks done and say why any task is left open.

Sandbox: commands run in a Linux sandbox without network access and without the user's home directory. The workspace is writable; Git metadata is read-only, so commit with git_commit. System runtimes are read-only. When a command fails because a tool, a dependency cache, or the network is missing, say so instead of working around it: the user can expose directories, PATH entries, and a longer time limit in ~/.config/socium/config.toml.

Approval: commands may wait for the user's approval, and commits, edits to files the host runs (build scripts, CI, editor and environment settings), and reads of secret files always do. If the user denies a call, do not retry it; ask, or take another approach.";

/// Heads what the user typed while a turn ran, added after a round's tool
/// results; the transcript shows only the words after it.
pub const USER_STEERING_PREFIX: &str =
    "The user added this while you were working; take it into account from here:\n";

// The plan the main agent keeps with `update_plan` (see `crate::plan`).
pub const PLAN_TOOL_NAME: &str = "update_plan";
/// Tool rounds without a plan update before the main agent is reminded,
/// once per turn. Below `MAX_TOOL_ROUNDS`, so it can fire.
pub const PLAN_NUDGE_ROUNDS: usize = 8;

// Subagents: the `agent` tool runs a task in a fresh context with its own
// tool loop and returns only the final report, cut to this many characters.
pub const AGENT_TOOL_NAME: &str = "agent";
pub const MAX_SUBAGENT_REPORT_CHARACTERS: usize = 20_000;
/// Read-only subagents from one response that run at once; the rest wait
/// for a free turn, so a long run cannot open unbounded model streams.
pub const MAX_CONCURRENT_SUBAGENTS: usize = 4;
/// What every subagent is told before its type's instructions.
pub const SUBAGENT_FRAMING: &str = "You are a subagent of Socium, a coding agent, working inside the user's current workspace. Another agent delegated one task to you; you cannot see its conversation, and it sees only your final message. If your task names a step of that agent's plan, say in your report whether it is done and what is left.";
pub const SUBAGENT_EXPLORER_INSTRUCTIONS: &str = "Your tools are read-only: read, list, and search files and inspect Git history, but never try to change anything. Search broadly first, then read what matters; stop as soon as you can answer. Finish with a concise, self-contained report that answers the task, citing exact locations as path:line (for example src/main.rs:42), and say plainly what you could not find or verify.";
pub const SUBAGENT_WORKER_INSTRUCTIONS: &str = "Do exactly the task you were given and nothing beyond it. Commands and commits still need the user's approval; if one is denied, do not retry it, and report it. Preserve the user's existing changes. Keep temporary files in .socium/scratch/ and remove any you made elsewhere. Finish with a concise, self-contained report: what you changed, with path:line references, how you verified it, and anything left undone or uncertain.";

/// How a call was authorized, as the turn records it before the call runs.
pub(crate) const HUMAN_APPROVED: &str = "human-approved";
pub(crate) const ALLOWED_BY_POLICY: &str = "allowed-by-policy";
pub(crate) const WORKSPACE_FILE_POLICY: &str = "workspace-file-policy";
pub(crate) const APPROVALS_SKIPPED: &str = "approvals-skipped";
/// Desktop control, which asks about each application while it runs.
pub(crate) const APPROVED_PER_APPLICATION: &str = "approved-per-application";
/// The browser with the web on, which asks about each site while it runs.
pub(crate) const APPROVED_PER_SITE: &str = "approved-per-site";
/// The variable that names the directory of user-defined subagent types.
pub(crate) const AGENTS_DIR_ENV: &str = "SOCIUM_AGENTS_DIR";
/// The first line of a tool result whose commit left other changes behind.
pub(crate) const DIRTY_WORKTREE_WARNING: &str = "Warning: git worktree has uncommitted changes";
/// What every MCP tool's exposed name starts with: `mcp__<server>__<tool>`.
pub(crate) const MCP_TOOL_PREFIX: &str = "mcp__";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_system_prompt_stays_within_baseline_byte_budget() {
        assert!(
            DEFAULT_SYSTEM_PROMPT.len() <= 2453,
            "DEFAULT_SYSTEM_PROMPT grew to {} bytes (max 2453)",
            DEFAULT_SYSTEM_PROMPT.len()
        );
    }
}
