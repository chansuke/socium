//! Reading a page: its accessibility tree as text, with a name for each
//! element that the model can act on.
use super::Driver;
use crate::tool_error::ToolError;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

const MAX_CHARS: usize = 50_000;
const DEFAULT_DEPTH: usize = 15;
const MAX_NAME: usize = 300;
const MAX_FOUND: usize = 20;

/// Roles that only group others or repeat the text above them.
const SILENT: &[&str] = &["generic", "none", "InlineTextBox", "LineBreak", ""];
const INTERACTIVE: &[&str] = &[
    "button",
    "checkbox",
    "combobox",
    "link",
    "listbox",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "option",
    "radio",
    "searchbox",
    "slider",
    "spinbutton",
    "switch",
    "tab",
    "textbox",
    "treeitem",
];
/// States worth a word when they are set.
const STATES: &[&str] = &[
    "checked", "disabled", "expanded", "focused", "invalid", "pressed", "readonly", "required",
    "selected",
];

/// Which part of a page to read.
#[derive(Default)]
pub(super) struct Reading {
    pub(super) interactive: bool,
    pub(super) depth: Option<usize>,
    /// Only what lies in this element.
    pub(super) within: Option<i64>,
}

struct Element {
    line: String,
    role: String,
    node: Option<i64>,
    depth: usize,
}

/// The tree of one page with its frames.
struct Tree {
    nodes: HashMap<String, Value>,
    /// The root of the document in a frame, by the element that holds it.
    frames: HashMap<i64, String>,
    root: String,
}

impl Tree {
    fn read(driver: &Driver<'_>, session: &str) -> Result<Self, ToolError> {
        let send = |method: &str, params: Value| driver.send(Some(session), method, params);
        let frame_tree = send("Page.getFrameTree", json!({}))?;
        let mut nodes = HashMap::new();
        let mut frames = HashMap::new();
        let mut root = String::new();
        // Leave to read a page of the web is no leave to read what it shows
        // of other sites.
        let foreign = match driver.is_web() {
            true => super::frames::foreign_in(&frame_tree["frameTree"]),
            false => Vec::new(),
        };
        let mut waiting = vec![(&frame_tree["frameTree"], true)];
        while let Some((frame, is_main)) = waiting.pop() {
            if foreign.iter().any(|id| frame["frame"]["id"] == *id) {
                continue;
            }
            waiting.extend(
                frame["childFrames"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|child| (child, false)),
            );
            let id = &frame["frame"]["id"];
            // A frame may go away while the page is read.
            let read = send("Accessibility.getFullAXTree", json!({"frameId": id}));
            let mut read = match read {
                Ok(read) => read,
                Err(err) if is_main => return Err(err),
                Err(_) => continue,
            };
            let Value::Array(found) = read["nodes"].take() else {
                continue;
            };
            // Node IDs are unique only within one frame.
            let prefix = id.as_str().unwrap_or_default();
            let first = found
                .iter()
                .find(|node| node["parentId"].is_null())
                .and_then(|node| node["nodeId"].as_str())
                .map(|node| format!("{prefix}/{node}"))
                .unwrap_or_default();
            if is_main {
                root = first;
            } else if let Ok(owner) = send("DOM.getFrameOwner", json!({"frameId": id}))
                && let Some(owner) = owner["backendNodeId"].as_i64()
            {
                frames.insert(owner, first);
            }
            for mut node in found {
                let name = format!("{prefix}/{}", node["nodeId"].as_str().unwrap_or_default());
                if let Some(children) = node["childIds"].as_array_mut() {
                    for child in children {
                        *child = format!("{prefix}/{}", child.as_str().unwrap_or_default()).into();
                    }
                }
                nodes.insert(name, node);
            }
        }
        Ok(Self {
            nodes,
            frames,
            root,
        })
    }

    /// The elements to show, in the order of the page.
    fn elements(&self, reading: &Reading) -> Vec<Element> {
        let start = match reading.within {
            None => Some(self.root.as_str()),
            Some(wanted) => self
                .nodes
                .iter()
                .find(|(_, node)| node["backendDOMNodeId"].as_i64() == Some(wanted))
                .map(|(id, _)| id.as_str()),
        };
        let mut elements = Vec::new();
        let mut seen = HashSet::new();
        // An explicit stack: a page may nest deeper than a thread's stack.
        let mut waiting: Vec<(&str, usize, &str)> =
            start.into_iter().map(|id| (id, 0, "")).collect();
        while let Some((id, depth, parent_name)) = waiting.pop() {
            let Some(node) = self.nodes.get(id) else {
                continue;
            };
            if !seen.insert(id) {
                continue;
            }
            let role = node["role"]["value"].as_str().unwrap_or_default();
            let name = node["name"]["value"].as_str().unwrap_or_default().trim();
            let is_text = role == "StaticText";
            let is_shown = node["ignored"] != true
                && !SILENT.contains(&role)
                // The text of a link or button is its name already.
                && !(is_text && (name.is_empty() || parent_name.contains(name)));
            let (depth, below) = if is_shown {
                (depth, depth + 1)
            } else {
                (depth, depth)
            };
            if is_shown && depth > reading.depth.unwrap_or(DEFAULT_DEPTH) {
                continue;
            }
            if is_shown && (!reading.interactive || INTERACTIVE.contains(&role)) {
                elements.push(Element {
                    line: line(node, role, name),
                    role: role.to_string(),
                    node: node["backendDOMNodeId"].as_i64().filter(|_| !is_text),
                    depth: if reading.interactive { 0 } else { depth },
                });
            }
            let parent_name = if is_shown { name } else { parent_name };
            let inner = node["backendDOMNodeId"]
                .as_i64()
                .and_then(|node| self.frames.get(&node))
                .map(String::as_str);
            let children = node["childIds"].as_array().into_iter().flatten();
            waiting.extend(
                inner
                    .into_iter()
                    .chain(children.filter_map(Value::as_str).rev())
                    .map(|child| (child, below, parent_name)),
            );
        }
        elements
    }
}

fn line(node: &Value, role: &str, name: &str) -> String {
    let short = |text: &str| -> String {
        let mut text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Some((end, _)) = text.char_indices().nth(MAX_NAME) {
            text.truncate(end);
            text.push('…');
        }
        text
    };
    let role = if role == "StaticText" { "text" } else { role };
    let mut line = role.to_string();
    if !name.is_empty() {
        let _ = write!(line, " {:?}", short(name));
    }
    let value = match &node["value"]["value"] {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        _ => String::new(),
    };
    if !value.is_empty() && value != name {
        let _ = write!(line, " value={:?}", short(&value));
    }
    for property in node["properties"].as_array().into_iter().flatten() {
        let state = property["name"].as_str().unwrap_or_default();
        let value = &property["value"]["value"];
        let is_set = match value {
            Value::Bool(is_set) => *is_set,
            Value::String(value) => value != "false",
            _ => false,
        };
        if STATES.contains(&state) && is_set {
            let _ = write!(line, " {state}");
        }
    }
    line
}

impl Driver<'_> {
    pub(super) fn read_page(
        &self,
        tab: Option<u32>,
        reading: &Reading,
    ) -> Result<String, ToolError> {
        let (number, session) = self.tab(tab)?;
        let elements = Tree::read(self, &session)?.elements(reading);
        let text = self.list(number, &elements, usize::MAX)?;
        Ok(if text.is_empty() {
            "The page shows nothing to read.".into()
        } else {
            text
        })
    }

    /// The elements whose role and name share the most words with `query`.
    pub(super) fn find(&self, tab: Option<u32>, query: &str) -> Result<String, ToolError> {
        let (number, session) = self.tab(tab)?;
        let words: Vec<String> = query
            .to_lowercase()
            .split(|character: char| !character.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(String::from)
            .collect();
        let reading = Reading {
            depth: Some(usize::MAX),
            ..Reading::default()
        };
        let mut found: Vec<(usize, Element)> = Tree::read(self, &session)?
            .elements(&reading)
            .into_iter()
            .filter(|element| element.node.is_some())
            .map(|element| (score(&words, &element), element))
            .filter(|(score, _)| *score > 0)
            .collect();
        found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        let found: Vec<Element> = found
            .into_iter()
            .map(|(_, element)| Element {
                depth: 0,
                ..element
            })
            .collect();
        let text = self.list(number, &found, MAX_FOUND)?;
        Ok(if text.is_empty() {
            format!("Nothing on the page matches {query:?}. Use read_page to see what there is.")
        } else {
            text
        })
    }

    fn list(&self, tab: u32, elements: &[Element], most: usize) -> Result<String, ToolError> {
        let mut state = self.world().lock();
        let tab = state.tab(Some(tab))?;
        let mut text = String::new();
        let mut length = 0;
        for element in elements.iter().take(most) {
            let mut line = format!("{}{}", "  ".repeat(element.depth.min(20)), element.line);
            if let Some(node) = element.node {
                let _ = write!(line, " [ref_{}]", tab.name(node));
            }
            line.push('\n');
            length += line.chars().count();
            if length > MAX_CHARS {
                let _ = write!(
                    text,
                    "The rest is left out after {MAX_CHARS} characters. Read less with depth, ref or filter \"interactive\"."
                );
                break;
            }
            text.push_str(&line);
        }
        Ok(text.trim_end().to_string())
    }
}

fn score(words: &[String], element: &Element) -> usize {
    let line = element.line.to_lowercase();
    let matching = words.iter().filter(|word| line.contains(*word)).count();
    // Between equal matches, what can be used comes first.
    match matching {
        0 => 0,
        _ => matching * 2 + usize::from(INTERACTIVE.contains(&element.role.as_str())),
    }
}
