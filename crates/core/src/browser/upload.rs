//! Giving a page files of the workspace (ADR 27). On the web the user sees
//! what is in each file and which page gets it, every time.
use super::actions::Target;
use super::site::Site;
use super::{BrowserControl, Driver, Profile};
use crate::tool_error::ToolError;
use serde_json::{Value, json};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_FILES: usize = 10;
/// Most characters of a file that the question shows.
const MAX_SHOWN: usize = 20_000;
/// How long a click may take to ask for files.
const CHOOSER_PATIENCE: Duration = Duration::from_secs(5);

/// A file as it was when the user was asked about it.
struct Given {
    /// As the model named it.
    path: String,
    name: PathBuf,
    body: Vec<u8>,
}

/// A page that asked for files after a click.
pub(super) struct Chooser {
    pub(super) session: String,
    /// The field they go to; `None` for a page that takes them by a script.
    pub(super) node: Option<i64>,
}

/// What files were given to pages, kept as long as a page may read them.
#[derive(Default)]
pub(super) struct Copies {
    place: Option<Profile>,
    last: u32,
}

impl Copies {
    /// A copy that nothing in the sandbox can change after the user has
    /// seen it, under the same name.
    fn add(&mut self, parent: &Path, file: &Given) -> std::io::Result<PathBuf> {
        let place = match &self.place {
            Some(place) => place,
            None => self.place.insert(Profile::fresh(parent)?),
        };
        self.last += 1;
        let directory = place.path().join(self.last.to_string());
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let copy = directory.join(&file.name);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&copy)?
            .write_all(&file.body)?;
        Ok(copy)
    }
}

impl BrowserControl {
    fn copies(&self, files: &[Given]) -> std::io::Result<Vec<PathBuf>> {
        let mut copies = self.copies.lock().unwrap_or_else(|err| err.into_inner());
        files
            .iter()
            .map(|file| copies.add(&self.runtime_dir, file))
            .collect()
    }
}

impl Driver<'_> {
    /// Puts `paths` in the file field `target`, or in the one that opens
    /// when `target` is clicked.
    pub(super) fn upload(
        &self,
        tab: u32,
        session: &str,
        target: &Target,
        paths: &[String],
    ) -> Result<String, ToolError> {
        if paths.is_empty() || paths.len() > MAX_FILES {
            return Err(format!("file_upload needs paths, 1 to {MAX_FILES} of them").into());
        }
        let files = self.files(paths)?;
        let Target::Ref { r#ref } = target else {
            return Err("file_upload needs a ref as target".into());
        };
        let named = self.node(tab, r#ref)?;
        let (node, takes_many) = match self.file_field(session, named)? {
            Some(takes_many) => (named, takes_many),
            None => {
                let node = self.opened_field(tab, session, target)?;
                let takes_many = self
                    .file_field(session, node)?
                    .ok_or("The page asked for files, but not for a file field")?;
                (node, takes_many)
            }
        };
        if files.len() > 1 && !takes_many {
            return Err("The field takes one file".into());
        }
        if self.is_web() {
            let (before, _) = self.place(session)?;
            self.ask_for_files(&before, &files)?;
            if self.place(session)?.0 != before {
                return Err("The page went elsewhere meanwhile, so it got no file".into());
            }
        }
        let copies = self
            .browser
            .copies(&files)
            .map_err(|err| format!("The files could not be prepared: {err}"))?;
        self.send(
            Some(session),
            "DOM.setFileInputFiles",
            json!({"files": copies, "backendNodeId": node}),
        )?;
        self.settle();
        Ok(format!("The page has {}.", paths.join(", ")))
    }

    fn files(&self, paths: &[String]) -> Result<Vec<Given>, ToolError> {
        let root = self.call.workspace_root;
        let site = Site::open(root, ".", self.call.sensitive)?;
        paths
            .iter()
            .map(|path| {
                let relative = Path::new(path).strip_prefix(root).unwrap_or(path.as_ref());
                let body = site
                    .file(relative)
                    .map_err(|why| format!("{path}: {why}"))?;
                let name = relative.file_name().ok_or("A path has no file name")?;
                Ok(Given {
                    path: path.clone(),
                    name: name.into(),
                    body,
                })
            })
            .collect()
    }

    /// Whether `node` takes several files; `None` when it is no file field.
    fn file_field(&self, session: &str, node: i64) -> Result<Option<bool>, ToolError> {
        let described = self.send(
            Some(session),
            "DOM.describeNode",
            json!({"backendNodeId": node}),
        )?;
        let node = &described["node"];
        let attributes: Vec<&str> = node["attributes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let value_of = |name: &str| {
            attributes
                .chunks(2)
                .find(|pair| pair[0] == name)
                .and_then(|pair| pair.get(1))
        };
        let is_field = node["nodeName"] == "INPUT"
            && value_of("type").is_some_and(|kind| kind.eq_ignore_ascii_case("file"));
        Ok(is_field.then(|| value_of("multiple").is_some()))
    }

    /// The field a click on `target` asks files for. Many pages hide it
    /// behind a button.
    fn opened_field(&self, tab: u32, session: &str, target: &Target) -> Result<i64, ToolError> {
        let point = self.point(tab, session, target)?;
        self.world().lock().chooser = None;
        let intercept = |enabled: bool| {
            self.send(
                Some(session),
                "Page.setInterceptFileChooserDialog",
                json!({"enabled": enabled}),
            )
        };
        intercept(true)?;
        let clicked = self
            .mouse(session, "mouseMoved", point, "none", 0, 0)
            .and_then(|()| self.mouse(session, "mousePressed", point, "left", 1, 0))
            .and_then(|()| self.mouse(session, "mouseReleased", point, "left", 1, 0));
        if clicked.is_ok() {
            self.wait(CHOOSER_PATIENCE, |state| state.chooser.is_some());
        }
        let stopped = intercept(false);
        clicked?;
        stopped?;
        self.world()
            .lock()
            .chooser
            .take()
            .filter(|chooser| chooser.session == session)
            .and_then(|chooser| chooser.node)
            .ok_or_else(|| "It is no file field, and a click on it asked for no file".into())
    }

    fn ask_for_files(&self, url: &str, files: &[Given]) -> Result<(), ToolError> {
        if !self.call.control.is_interactive() {
            return Err(
                "Files go to a site only when the user agrees, and no one can answer here".into(),
            );
        }
        let names: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
        let review: Vec<String> = files.iter().map(Given::shown).collect();
        let approved = self.approve(
            &format!(
                "The model wants to give {} to the page {}",
                names.join(", "),
                super::leave::shown(url)
            ),
            "Outside the sandbox, with network. The page gets each file whole and can send it on at once, without asking again",
            &review.join("\n"),
            None,
        );
        if approved {
            Ok(())
        } else {
            Err("The user did not allow the files to be sent. Do not ask for the same again; ask the user how to proceed if it is needed.".into())
        }
    }
}

impl Given {
    /// What the user is shown of it.
    fn shown(&self) -> String {
        let size = self.body.len();
        let head = format!("File {:?}, {size} bytes", self.path);
        let text = std::str::from_utf8(&self.body)
            .ok()
            .filter(|text| !text.contains('\0'));
        let Some(text) = text else {
            return format!("{head}: not text, so its content is not shown here");
        };
        let end = text.char_indices().nth(MAX_SHOWN).map(|(end, _)| end);
        let start: String = text[..end.unwrap_or(size)]
            .chars()
            .map(|c| match c {
                '\n' | '\t' => c,
                c if c.is_control() => char::REPLACEMENT_CHARACTER,
                c => c,
            })
            .collect();
        match end {
            Some(end) => format!(
                "{head}, of which this is the start:\n{start}\n({} more characters are not shown)",
                text[end..].chars().count()
            ),
            None => format!("{head}:\n{start}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn given(body: &[u8]) -> String {
        Given {
            path: "a.txt".into(),
            name: "a.txt".into(),
            body: body.to_vec(),
        }
        .shown()
    }

    #[test]
    fn the_user_is_told_what_is_not_shown_of_a_file() {
        assert_eq!(
            given("名前\n".as_bytes()),
            "File \"a.txt\", 7 bytes:\n名前\n"
        );
        assert!(given(b"a\x1b[2Jb").contains("a\u{fffd}[2Jb"));
        assert!(given(b"\x89PNG\0").ends_with("its content is not shown here"));
        let long = given("é".repeat(MAX_SHOWN + 3).as_bytes());
        assert!(
            long.ends_with("(3 more characters are not shown)"),
            "{long}"
        );
    }
}
