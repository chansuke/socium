//! Pre-stop verification gate: when the main agent edits workspace code or
//! files in a repository with code or tests and tries to finish the turn
//! without a passing `run_command` after the last edit, nudges it once to
//! run verification first.

use crate::agent::subagent::catalog::SubagentCatalog;
use crate::constants::{AGENT_TOOL_NAME, TEXT_EDITOR_TOOL_NAME};
use crate::instructions::touched_paths;
use crate::plan::{PlanLedger, TaskStatus};
use serde_json::Value;
use std::path::Path;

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

#[derive(Default)]
pub(crate) struct TurnVerificationTracker {
    edited_paths: Vec<String>,
    last_workspace_edit_round: Option<usize>,
    last_command_round: Option<usize>,
    last_passing_command_round: Option<usize>,
    last_command_failed: bool,
    rejections: usize,
}

impl TurnVerificationTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn observe_tool_call(
        &mut self,
        round: usize,
        name: &str,
        input: &Value,
        is_error: bool,
        subagents: &SubagentCatalog,
    ) {
        if name == "run_command" {
            self.last_command_round = Some(round);
            if is_error {
                self.last_command_failed = true;
            } else {
                self.last_passing_command_round = Some(round);
                self.last_command_failed = false;
            }
            return;
        }
        if is_error {
            return;
        }
        match name {
            "apply_patch" => {
                let paths: Vec<String> = touched_paths(name, input)
                    .into_iter()
                    .filter(|p| !is_scratch_path(p))
                    .collect();
                if !paths.is_empty() {
                    for path in paths {
                        if !self.edited_paths.contains(&path) {
                            self.edited_paths.push(path);
                        }
                    }
                    self.last_workspace_edit_round = Some(round);
                }
            }
            TEXT_EDITOR_TOOL_NAME => {
                if input.get("command").and_then(Value::as_str) == Some("view") {
                    return;
                }
                let paths: Vec<String> = touched_paths(name, input)
                    .into_iter()
                    .filter(|p| !is_scratch_path(p))
                    .collect();
                if !paths.is_empty() {
                    for path in paths {
                        if !self.edited_paths.contains(&path) {
                            self.edited_paths.push(path);
                        }
                    }
                    self.last_workspace_edit_round = Some(round);
                }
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
                    if !self.edited_paths.iter().any(String::is_empty) {
                        self.edited_paths.push(String::new());
                    }
                    self.last_workspace_edit_round = Some(round);
                }
            }
            _ => {}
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
        let edit_round = self.last_workspace_edit_round?;
        if !requires_command_verification(workspace_root, &self.edited_paths) {
            return None;
        }
        let command_failed_after_edit = self.last_command_failed
            && self
                .last_command_round
                .is_some_and(|cmd_round| cmd_round >= edit_round);
        let unverified_edit = self
            .last_passing_command_round
            .is_none_or(|cmd_round| cmd_round < edit_round);
        let (reason, base_prompt) = if command_failed_after_edit {
            (
                "last_verification_command_failed",
                "Your last verification command failed. Fix the remaining issue and re-run the verification command with run_command before finishing.",
            )
        } else if unverified_edit {
            (
                "workspace_edited_without_verification",
                "You edited workspace files without running a verification command afterwards. Run the project's tests or build with run_command to verify your changes before finishing.",
            )
        } else {
            return None;
        };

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

    #[test]
    fn read_only_turn_without_edits_never_triggers_rejection() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("lib.py"), "x = 1\n").unwrap();
        let subagents = SubagentCatalog::builtin();
        let mut tracker = TurnVerificationTracker::new();
        tracker.observe_tool_call(
            1,
            "read_file",
            &json!({"path": "lib.py"}),
            false,
            &subagents,
        );
        tracker.observe_tool_call(
            1,
            "search_text",
            &json!({"pattern": "x"}),
            false,
            &subagents,
        );
        tracker.observe_tool_call(
            1,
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
            1,
            "apply_patch",
            &json!({"patch": "*** Begin Patch\n*** Add File: .socium/scratch/probe.py\n+print(1)\n*** End Patch"}),
            false,
            &subagents,
        );
        tracker.observe_tool_call(
            1,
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
            1,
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
            1,
            TEXT_EDITOR_TOOL_NAME,
            &json!({"command": "str_replace", "path": "lib.py", "old_str": "1", "new_str": "2"}),
            false,
            &subagents,
        );
        tracker.observe_tool_call(
            1,
            "run_command",
            &json!({"command": ["pytest"]}),
            false,
            &subagents,
        );
        assert!(
            tracker.check_before_stop(root.path(), None).is_none(),
            "passing command in the same round verifies the edit"
        );

        // A later edit in round 2 invalidates the round 1 command.
        tracker.observe_tool_call(
            2,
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
            1,
            TEXT_EDITOR_TOOL_NAME,
            &json!({"command": "str_replace", "path": "lib.py", "old_str": "1", "new_str": "2"}),
            false,
            &subagents,
        );
        failing.observe_tool_call(
            2,
            "run_command",
            &json!({"command": ["pytest"]}),
            true,
            &subagents,
        );
        let rejection = failing
            .check_before_stop(root.path(), None)
            .expect("failing final verification command must reject once");
        assert_eq!(rejection.reason, "last_verification_command_failed");
    }

    #[test]
    fn config_only_repository_skips_verification_while_code_repository_verifies_config_edits() {
        let config_only = tempfile::tempdir().unwrap();
        std::fs::write(config_only.path().join("settings.ini"), "[server]\n").unwrap();
        let subagents = SubagentCatalog::builtin();
        let mut tracker = TurnVerificationTracker::new();
        tracker.observe_tool_call(
            1,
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
