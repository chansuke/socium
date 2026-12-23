//! Which code files a command changed, found by listing them before and
//! after it.

use super::{BUILD_FILES, CODE_EXTENSIONS, IGNORED_DIRS};
use crate::access::{FileId, file_id};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Entries one listing reads. A larger workspace is not listed, since that
/// would hold up every command.
const MAX_ENTRIES: usize = 50_000;

/// Where builds and environments put code nobody edits.
const GENERATED_DIRS: &[&str] = &["dist", "build", "out", "coverage", "venv", ".venv"];

/// The workspace's code and build files as they were at one moment, by
/// identity and size: two writes within one clock tick share a change time.
pub(crate) struct CodeSnapshot(BTreeMap<PathBuf, (FileId, u64)>);

impl CodeSnapshot {
    /// `None` when the workspace cannot be listed within `MAX_ENTRIES`.
    pub(crate) fn take(root: &Path) -> Option<Self> {
        Self::take_within(root, MAX_ENTRIES)
    }

    fn take_within(root: &Path, mut entries_left: usize) -> Option<Self> {
        let mut files = BTreeMap::new();
        let mut directories = vec![PathBuf::new()];
        while let Some(directory) = directories.pop() {
            // A directory that cannot be read, or is gone by now, holds
            // nothing to compare.
            let Ok(entries) = std::fs::read_dir(root.join(&directory)) else {
                continue;
            };
            for entry in entries.flatten() {
                entries_left = entries_left.checked_sub(1)?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                let path = directory.join(entry.file_name());
                if file_type.is_dir() {
                    if !IGNORED_DIRS.contains(&&*name) && !GENERATED_DIRS.contains(&&*name) {
                        directories.push(path);
                    }
                } else if is_code(Path::new(&*name))
                    && let Ok(metadata) = entry.metadata()
                {
                    files.insert(path, (file_id(&metadata), metadata.len()));
                }
            }
        }
        Some(Self(files))
    }

    /// Files created, replaced, written, or removed between the two.
    pub(crate) fn changed_since(&self, before: &Self) -> Vec<String> {
        let written = self
            .0
            .iter()
            .filter(|(path, id)| before.0.get(*path) != Some(*id));
        let removed = before
            .0
            .iter()
            .filter(|(path, _)| !self.0.contains_key(*path));
        written
            .chain(removed)
            .map(|(path, _)| path.to_string_lossy().into_owned())
            .collect()
    }
}

fn is_code(name: &Path) -> bool {
    name.to_str()
        .is_some_and(|name| BUILD_FILES.contains(&name))
        || name
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                CODE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
            })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_names_code_that_was_written_created_or_removed_and_nothing_else() {
        let root = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        for path in ["src/kept.rs", "src/written.rs", "removed.py"] {
            write(path, "one");
        }
        let before = CodeSnapshot::take(root.path()).unwrap();
        assert!(before.changed_since(&before).is_empty());

        write("src/written.rs", "two!");
        write("Makefile", "all:");
        write("notes.md", "text");
        write("dist/bundle.js", "built");
        write("target/debug/out.rs", "built");
        write(".socium/scratch/probe.py", "probe");
        std::fs::remove_file(root.path().join("removed.py")).unwrap();
        let after = CodeSnapshot::take(root.path()).unwrap();
        assert_eq!(
            after.changed_since(&before),
            ["Makefile", "src/written.rs", "removed.py"]
        );
    }

    #[test]
    fn a_workspace_with_too_many_entries_is_not_listed() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..3 {
            std::fs::write(root.path().join(format!("{index}.rs")), "").unwrap();
        }
        assert!(CodeSnapshot::take_within(root.path(), 3).is_some());
        assert!(CodeSnapshot::take_within(root.path(), 2).is_none());
    }
}
