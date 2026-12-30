//! Pre-stop verification gate: when the main agent edits workspace code or
//! files in a repository with code or tests and tries to finish the turn
//! without a passing check after the last edit, nudges it once to run one
//! first, and tells the user when the turn still ends without one. Which
//! commands are checks is decided in `command`; edits that commands make
//! are found in `changes`.

mod changes;
mod command;

use crate::agent::subagent::catalog::SubagentCatalog;
use crate::constants::{AGENT_TOOL_NAME, TEXT_EDITOR_TOOL_NAME};
use crate::instructions::touched_paths;
use crate::plan::{PlanLedger, TaskStatus};
use changes::CodeSnapshot;
use command::{CommandKind, command_kind};
use serde_json::Value;
use std::path::Path;

/// Ends a turn whose last code change no check covers.
const UNVERIFIED_NOTICE: &str =
    "Code was changed in this turn, but no check passed after the last change.";

pub(crate) const MAX_VERIFY_REJECTIONS: usize = 1;

const BUILD_FILES: &[&str] = &[
    "Cargo.toml",
    "pyproject.toml",
    "package.json",
    "Makefile",
    "GNUmakefile",
    "Justfile",
    "CMakeLists.txt",
    "build.gradle",
    "go.mod",
    "setup.py",
    "pytest.ini",
];

const CODE_EXTENSIONS: &[&str] = &[
    "py", "rs", "sh", "bash", "c", "cc", "cpp", "cxx", "h", "hpp", "go", "js", "jsx", "ts", "tsx",
    "mjs", "cjs", "java", "kt", "rb", "php", "zig", "lua", "pl", "swift", "scala",
];

const NON_CODE_EXTENSIONS: &[&str] = &[
    "ini", "md", "txt", "json", "toml", "yaml", "yml", "cfg", "conf", "lock", "csv",
];

const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".socium",
    "target",
    "__pycache__",
    ".pytest_cache",
    "node_modules",
];

pub(crate) struct VerificationRejection {
    pub(crate) attempt: usize,
    pub(crate) reason: String,
    pub(crate) prompt: String,
}

/// One `run_command` call, from before it runs until its result.
pub(crate) struct CommandRun {
    kind: CommandKind,
    started: bool,
    before: Option<CodeSnapshot>,
}

impl CommandRun {
    pub(crate) fn new(input: &Value) -> Self {
        Self {
            kind: command_kind(input),
            started: false,
            before: None,
        }
    }

    /// Called once the call is allowed and about to run, so an edit the
    /// user makes while deciding is not taken for the command's.
    pub(crate) fn start(&mut self, workspace_root: &Path) {
        self.started = true;
        // What a check writes, such as generated code, it has checked.
        if self.kind != CommandKind::Check {
            self.before = CodeSnapshot::take(workspace_root);
        }
    }
}

/// How the workspace stands since the last edit.
#[derive(Clone, Copy, Default, PartialEq)]
enum Standing {
    /// Nothing was edited, or a check passed since.
    #[default]
    Settled,
    Unchecked,
    CheckFailed,
    /// A check was asked for but not allowed to run.
    CheckRefused,
}

/// What one turn edited and checked. It outlives a compaction in the middle
/// of the turn.
#[derive(Default)]
pub(crate) struct TurnVerificationTracker {
    edited_paths: Vec<String>,
    standing: Standing,
    rejections: usize,
}

impl TurnVerificationTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn edited(&mut self, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        for path in paths {
            if !self.edited_paths.contains(&path) {
                self.edited_paths.push(path);
            }
        }
        self.standing = Standing::Unchecked;
    }

    pub(crate) fn observe_command(
        &mut self,
        run: CommandRun,
        workspace_root: &Path,
        is_error: bool,
    ) {
        let changed = run
            .before
            .and_then(|before| Some(CodeSnapshot::take(workspace_root)?.changed_since(&before)))
            .unwrap_or_default();
        if !changed.is_empty() {
            self.edited(changed);
        } else if run.kind != CommandKind::Other && !self.edited_paths.is_empty() {
            self.standing = match (run.started, is_error) {
                (true, false) => Standing::Settled,
                (true, true) => Standing::CheckFailed,
                (false, _) if self.standing == Standing::Settled => Standing::Settled,
                (false, _) => Standing::CheckRefused,
            };
        }
    }

    pub(crate) fn observe_tool_call(
        &mut self,
        name: &str,
        input: &Value,
        is_error: bool,
        subagents: &SubagentCatalog,
    ) {
        if is_error {
            return;
        }
        match name {
            "apply_patch" | TEXT_EDITOR_TOOL_NAME => {
                if input.get("command").and_then(Value::as_str) == Some("view") {
                    return;
                }
                self.edited(
                    touched_paths(name, input)
                        .into_iter()
                        .filter(|p| !is_scratch_path(p))
                        .collect(),
                );
            }
            AGENT_TOOL_NAME => {
                let writable = input
                    .get("agent_type")
                    .and_then(Value::as_str)
                    .and_then(|agent_type| subagents.find(agent_type))
                    // Every MCP server counts as one that may write, so an
                    // edit is never missed.
                    .is_some_and(|kind| kind.tools.may_change_workspace(&|_| false));
                if writable {
                    self.edited(vec![String::new()]);
                }
            }
            _ => {}
        }
    }

    /// Called once the model looked at a page. That checks the edits when
    /// `has_shown` says a page was given every edited code file as it is
    /// now. A check that failed still has to pass.
    pub(crate) fn observe_page(&mut self, has_shown: impl Fn(&str) -> bool) {
        // An empty path stands for edits whose files are not known.
        let mut code = self
            .edited_paths
            .iter()
            .filter(|path| path.is_empty() || is_code_or_build_path(path))
            .peekable();
        if self.standing != Standing::CheckFailed
            && code.peek().is_some()
            && code.all(|path| has_shown(path))
        {
            self.standing = Standing::Settled;
        }
    }

    pub(crate) fn check_before_stop(
        &mut self,
        workspace_root: &Path,
        plan: Option<&PlanLedger>,
    ) -> Option<VerificationRejection> {
        if self.rejections >= MAX_VERIFY_REJECTIONS {
            return None;
        }
        let (reason, base_prompt) = match self.standing {
            // Asking again for what was refused would only be refused again.
            Standing::Settled | Standing::CheckRefused => return None,
            Standing::CheckFailed => (
                "last_verification_command_failed",
                "Your last verification command failed. Fix the remaining issue and re-run the verification command with run_command before finishing.",
            ),
            Standing::Unchecked => (
                "workspace_edited_without_verification",
                "You edited workspace files without running a verification command afterwards. Run the project's tests or build with run_command to verify your changes before finishing.",
            ),
        };
        if !requires_command_verification(workspace_root, &self.edited_paths) {
            return None;
        }

        self.rejections += 1;
        let mut prompt = base_prompt.to_string();
        if plan.and_then(PlanLedger::plan).is_some_and(|current| {
            current.view().rows.iter().any(|task| {
                matches!(
                    task.status,
                    TaskStatus::Pending | TaskStatus::Active | TaskStatus::Blocked
                )
            })
        }) {
            prompt.push_str(
                " Also bring your plan up to date with update_plan if any task status changed.",
            );
        }
        Some(VerificationRejection {
            attempt: self.rejections,
            reason: reason.to_string(),
            prompt,
        })
    }

    /// What the user is told when the turn ends with code no check covers.
    pub(crate) fn unverified_notice(&self) -> Option<String> {
        (self.standing != Standing::Settled
            && self.edited_paths.iter().any(|p| is_code_or_build_path(p)))
        .then(|| UNVERIFIED_NOTICE.to_string())
    }
}

pub(crate) fn is_scratch_path(path: &str) -> bool {
    let mut trimmed = path.trim();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    let trimmed = trimmed.trim_end_matches('/');
    trimmed == ".socium/scratch" || trimmed.starts_with(".socium/scratch/")
}

pub(crate) fn is_code_or_build_path(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() || is_scratch_path(trimmed) {
        return false;
    }
    let p = Path::new(trimmed);
    let Some(file_name) = p.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if BUILD_FILES.contains(&file_name) {
        return true;
    }
    match p.extension().and_then(|e| e.to_str()) {
        Some(ext) => {
            let lower = ext.to_ascii_lowercase();
            if NON_CODE_EXTENSIONS.contains(&lower.as_str()) {
                false
            } else {
                CODE_EXTENSIONS.contains(&lower.as_str()) || !lower.is_empty()
            }
        }
        None => false,
    }
}

pub(crate) fn workspace_has_code_or_tests(workspace_root: &Path) -> bool {
    fn scan(dir: &Path, depth: usize, remaining: &mut usize) -> bool {
        if depth > 4 || *remaining == 0 {
            return false;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            if *remaining == 0 {
                return false;
            }
            *remaining -= 1;
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                if IGNORED_DIRS.contains(&name) {
                    continue;
                }
                if name == "tests" || name == "test" || scan(&path, depth + 1, remaining) {
                    return true;
                }
            } else if ft.is_file() {
                if BUILD_FILES.contains(&name) {
                    return true;
                }
                if let Some(ext) = path.extension().and_then(|e| e.to_str())
                    && CODE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
                {
                    return true;
                }
            }
        }
        false
    }
    let mut budget = 500;
    scan(workspace_root, 0, &mut budget)
}

pub(crate) fn requires_command_verification(
    workspace_root: &Path,
    edited_paths: &[String],
) -> bool {
    !edited_paths.is_empty()
        && (edited_paths.iter().any(|p| is_code_or_build_path(p))
            || workspace_has_code_or_tests(workspace_root))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn observe_run(
        tracker: &mut TurnVerificationTracker,
        root: &Path,
        input: Value,
        is_error: bool,
    ) {
        let mut run = CommandRun::new(&input);
        run.start(root);
        tracker.observe_command(run, root, is_error);
    }

    #[test]
    fn read_only_turn_without_edits_never_triggers_rejection() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("lib.py"), "x = 1\n").unwrap();
        let subagents = SubagentCatalog::builtin();
        let mut tracker = TurnVerificationTracker::new();
        tracker.observe_tool_call("read_file", &json!({"path": "lib.py"}), false, &subagents);
        tracker.observe_tool_call("search_text", &json!({"pattern": "x"}), false, &subagents);
        tracker.observe_tool_call(
            TEXT_EDITOR_TOOL_NAME,
            &json!({"command": "view", "path": "lib.py"}),
            false,
            &subagents,
        );
        assert!(tracker.check_before_stop(root.path(), None).is_none());
    }

    #[test]
    fn scratch_only_edits_never_trigger_rejection() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("lib.py"), "x = 1\n").unwrap();
        let subagents = SubagentCatalog::builtin();
        let mut tracker = TurnVerificationTracker::new();
        tracker.observe_tool_call(
            "apply_patch",
            &json!({"patch": "*** Begin Patch\n*** Add File: .socium/scratch/probe.py\n+print(1)\n*** End Patch"}),
            false,
            &subagents,
        );
        tracker.observe_tool_call(
            TEXT_EDITOR_TOOL_NAME,
            &json!({"command": "create", "path": "./.socium/scratch/check.py", "file_text": "pass\n"}),
            false,
            &subagents,
        );
        assert!(tracker.check_before_stop(root.path(), None).is_none());
    }

    #[test]
    fn code_edit_without_command_rejects_once_then_allows_stop() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("lib.py"), "x = 1\n").unwrap();
        let subagents = SubagentCatalog::builtin();
        let mut tracker = TurnVerificationTracker::new();
        tracker.observe_tool_call(
            "apply_patch",
            &json!({"patch": "*** Begin Patch\n*** Update File: lib.py\n@@\n-x = 1\n+x = 2\n*** End Patch"}),
            false,
            &subagents,
        );
        let first = tracker
            .check_before_stop(root.path(), None)
            .expect("first unverified stop must be rejected");
        assert_eq!(first.attempt, 1);
        assert_eq!(first.reason, "workspace_edited_without_verification");
        assert!(
            tracker.check_before_stop(root.path(), None).is_none(),
            "second stop must not loop"
        );
    }

    #[test]
    fn edit_after_earlier_passing_command_or_failing_last_command_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("lib.py"), "x = 1\n").unwrap();
        let subagents = SubagentCatalog::builtin();
        let mut tracker = TurnVerificationTracker::new();
        tracker.observe_tool_call(
            TEXT_EDITOR_TOOL_NAME,
            &json!({"command": "str_replace", "path": "lib.py", "old_str": "1", "new_str": "2"}),
            false,
            &subagents,
        );
        observe_run(
            &mut tracker,
            root.path(),
            json!({"command": ["pytest"]}),
            false,
        );
        assert!(
            tracker.check_before_stop(root.path(), None).is_none(),
            "passing command in the same round verifies the edit"
        );

        // A later edit in round 2 invalidates the round 1 command.
        tracker.observe_tool_call(
            TEXT_EDITOR_TOOL_NAME,
            &json!({"command": "str_replace", "path": "lib.py", "old_str": "2", "new_str": "3"}),
            false,
            &subagents,
        );
        let rejection = tracker
            .check_before_stop(root.path(), None)
            .expect("edit after command must require re-verification");
        assert_eq!(rejection.reason, "workspace_edited_without_verification");

        // Fresh tracker where the final verification command failed.
        let mut failing = TurnVerificationTracker::new();
        failing.observe_tool_call(
            TEXT_EDITOR_TOOL_NAME,
            &json!({"command": "str_replace", "path": "lib.py", "old_str": "1", "new_str": "2"}),
            false,
            &subagents,
        );
        observe_run(
            &mut failing,
            root.path(),
            json!({"command": ["pytest"]}),
            true,
        );
        let rejection = failing
            .check_before_stop(root.path(), None)
            .expect("failing final verification command must reject once");
        assert_eq!(rejection.reason, "last_verification_command_failed");
    }

    #[test]
    fn a_page_checks_only_the_code_it_was_given() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("cart.js"), "1\n").unwrap();
        let after = |edited: &[&str], failed_check: bool, shown: &[&str]| {
            let mut tracker = TurnVerificationTracker::new();
            tracker.edited(edited.iter().map(|path| (*path).to_string()).collect());
            if failed_check {
                let test = json!({"command": ["pytest"]});
                observe_run(&mut tracker, root.path(), test, true);
            }
            tracker.observe_page(|path| shown.contains(&path));
            tracker.check_before_stop(root.path(), None).is_none()
        };
        assert!(after(&["cart.js", "README.md"], false, &["cart.js"]));
        assert!(!after(&["cart.js", "server.js"], false, &["cart.js"]));
        assert!(!after(&["cart.js", ""], false, &["cart.js"]));
        assert!(!after(&["README.md"], false, &[]));
        assert!(!after(&["cart.js"], true, &["cart.js"]));
    }

    #[test]
    fn config_only_repository_skips_verification_while_code_repository_verifies_config_edits() {
        let config_only = tempfile::tempdir().unwrap();
        std::fs::write(config_only.path().join("settings.ini"), "[server]\n").unwrap();
        let subagents = SubagentCatalog::builtin();
        let mut tracker = TurnVerificationTracker::new();
        tracker.observe_tool_call(
            TEXT_EDITOR_TOOL_NAME,
            &json!({"command": "str_replace", "path": "settings.ini", "old_str": "[server]", "new_str": "[client]"}),
            false,
            &subagents,
        );
        assert!(
            tracker
                .check_before_stop(config_only.path(), None)
                .is_none(),
            "a repository with only settings.ini has no test or build command to run"
        );

        // Adding a code file to the workspace makes config edits verifiable.
        std::fs::write(config_only.path().join("app.py"), "pass\n").unwrap();
        let rejection = tracker
            .check_before_stop(config_only.path(), None)
            .expect("a repository with code must verify config edits");
        assert_eq!(rejection.attempt, 1);
    }
}
