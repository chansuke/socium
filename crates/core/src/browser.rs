//! The browser tools of one session (ADR 27): `browser_files` chooses the
//! workspace directory that pages come from, and `browser` opens, reads and
//! operates them in a Chrome that cannot reach any network.
use crate::chrome::{Chrome, Connection, Event};
use crate::control::TaskControl;
use crate::conversation::{ToolContent, ToolDefinition};
use crate::images::ImageStore;
use crate::settings::{BrowserSettings, PathPatterns};
use crate::tool_error::ToolError;
use base64::Engine as _;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

mod actions;
mod keys;
mod page;
mod site;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) use actions::looks_at_a_page;
use site::{FileVersion, ORIGIN, Site};

pub(crate) const BROWSER_TOOL_NAME: &str = "browser";
pub(crate) const BROWSER_FILES_TOOL_NAME: &str = "browser_files";

/// Looked for in this order when the user names no program.
const PROGRAMS: &[&str] = &[
    "google-chrome-stable",
    "google-chrome",
    "chromium",
    "chromium-browser",
];
const VIEWPORT: (u32, u32) = (1_280, 800);
const CALL_PATIENCE: Duration = Duration::from_secs(20);
const START_PATIENCE: Duration = Duration::from_secs(30);
/// How long a page may stay busy before the model goes on anyway.
const SETTLE: Duration = Duration::from_secs(5);
/// How long nothing must happen for a page to count as done.
const QUIET: Duration = Duration::from_millis(150);
const TICK: Duration = Duration::from_millis(50);
/// Most notes of one kind that are kept for the next result.
const MAX_NOTES: usize = 20;

pub(crate) fn is_browser_tool(name: &str) -> bool {
    matches!(name, BROWSER_TOOL_NAME | BROWSER_FILES_TOOL_NAME)
}

pub(crate) fn tool_definitions() -> [ToolDefinition; 2] {
    [
        actions::definition(),
        ToolDefinition {
            name: BROWSER_FILES_TOOL_NAME.into(),
            description: format!(
                "Choose the workspace directory that the browser tool shows at {ORIGIN}/, such as the build output of a web app. \
                 No server is needed: each request reads the file as it is now. Files that are sensitive, and .git and .socium, are not served."
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "directory": {"type": "string", "description": "Relative to the workspace, such as dist, or . for all of it."}
                },
                "required": ["directory"],
                "additionalProperties": false
            }),
        },
    ]
}

/// One call of a browser tool.
#[derive(Clone, Copy)]
pub(crate) struct BrowserCall<'a> {
    pub(crate) workspace_root: &'a Path,
    pub(crate) input: &'a Value,
    pub(crate) control: &'a TaskControl,
    /// `None` for a model that reads no images.
    pub(crate) images: Option<&'a ImageStore>,
    pub(crate) sensitive: &'a PathPatterns,
}

/// The browser of one session. Chrome starts at the first use.
pub(crate) struct BrowserControl {
    program: Option<PathBuf>,
    path: String,
    language: Option<String>,
    /// Where the profile is made.
    runtime_dir: PathBuf,
    world: Arc<World>,
    running: Mutex<Option<Running>>,
}

/// What pages load and which there are. Chrome's events change it.
#[derive(Default)]
struct World {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    site: Option<Site>,
    tabs: Vec<Tab>,
    last_tab: u32,
    active: u32,
    /// When a page last loaded something.
    last_activity: Option<Instant>,
    /// What to tell the model with the next result.
    blocked: Vec<String>,
    dialogs: Vec<String>,
    /// How the running call accepts `confirm` and `prompt`. They are
    /// dismissed without one.
    dialog_answer: Option<Acceptance>,
    /// The workspace files pages were given, as they were then.
    shown: HashMap<PathBuf, FileVersion>,
}

struct Acceptance {
    /// For a prompt; its own default without one.
    text: Option<String>,
}

struct Tab {
    number: u32,
    /// Also the ID of its main frame.
    target: String,
    session: String,
    loading: bool,
    /// Whether its setup is known to be done.
    is_set_up: bool,
    /// The load that gave the document shown, as Chrome names it.
    document: String,
    /// The elements the model was shown, by the number in their name.
    /// Numbers are never used again, so an old name cannot mean another
    /// element.
    refs: HashMap<u64, i64>,
    names: HashMap<i64, u64>,
    last_ref: u64,
}

struct Running {
    // Before the profile, so Chrome has ended when that is removed.
    chrome: Chrome,
    _profile: Profile,
}

/// A directory of its own for one Chrome, removed with it.
struct Profile(PathBuf);

impl Profile {
    fn create(parent: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(parent)?;
        for number in 0u32.. {
            let path = parent.join(format!("browser-{}-{number}", std::process::id()));
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::other("no free name"))
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl BrowserControl {
    pub(crate) fn new(
        settings: &BrowserSettings,
        workspace_root: &Path,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let path = crate::mcp::path_outside(
            &env("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
            workspace_root,
        );
        let program = settings.program.clone().or_else(|| {
            std::env::split_paths(&path)
                .flat_map(|dir| PROGRAMS.iter().map(move |name| dir.join(name)))
                .find(|program| {
                    std::fs::metadata(program)
                        .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
                })
        });
        let runtime_dir = env("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(std::env::temp_dir)
            .join("socium");
        Self {
            program,
            path,
            language: env("LANG"),
            runtime_dir,
            world: Arc::default(),
            running: Mutex::default(),
        }
    }

    /// Another browser with the same settings, and no pages yet.
    pub(crate) fn separate(&self) -> Self {
        Self {
            program: self.program.clone(),
            path: self.path.clone(),
            language: self.language.clone(),
            runtime_dir: self.runtime_dir.clone(),
            world: Arc::default(),
            running: Mutex::default(),
        }
    }

    pub(crate) fn run(&self, name: &str, call: BrowserCall<'_>) -> Result<ToolContent, ToolError> {
        if name == BROWSER_FILES_TOOL_NAME {
            return self.choose_site(call).map(Into::into);
        }
        let connection = self.connection(call.control)?;
        actions::run(&Driver {
            connection,
            world: &self.world,
            call,
        })
    }

    /// Whether a page was given `file` as it is now.
    pub(crate) fn has_shown(&self, file: &Path) -> bool {
        let Ok(file) = file.canonicalize() else {
            return false;
        };
        let now = std::fs::metadata(&file).ok().and_then(FileVersion::of);
        now.is_some() && self.world.lock().shown.get(&file).copied() == now
    }

    fn choose_site(&self, call: BrowserCall<'_>) -> Result<String, ToolError> {
        let directory = call.input["directory"]
            .as_str()
            .ok_or("browser_files needs directory")?;
        let site = Site::open(call.workspace_root, directory, call.sensitive)?;
        let has_index = site.answer("/").status == 200;
        self.world.lock().site = Some(site);
        let directory = match directory {
            "." | "./" | "" => "the whole workspace",
            directory => directory,
        };
        Ok(if has_index {
            format!("{ORIGIN}/ shows {directory}. Open it with the browser tool.")
        } else {
            format!(
                "{ORIGIN}/ shows {directory}, which has no index.html. Open a file by its path, such as {ORIGIN}/page.html."
            )
        })
    }

    /// The connection to Chrome, started if none runs.
    fn connection(&self, control: &TaskControl) -> Result<Connection, ToolError> {
        let mut running = self.running.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(running) = running.as_mut()
            && running.chrome.is_running()
        {
            return Ok(running.chrome.connection().clone());
        }
        // One that crashed takes its tabs with it.
        *running = None;
        self.world.forget_tabs();
        let started = self.start(control)?;
        let connection = started.chrome.connection().clone();
        *running = Some(started);
        Ok(connection)
    }

    fn start(&self, control: &TaskControl) -> Result<Running, ToolError> {
        let program = self.program.as_ref().ok_or(
            "Chrome was not found. Install Google Chrome or Chromium, or name it as browser.program in config.toml",
        )?;
        let profile = Profile::create(&self.runtime_dir)
            .map_err(|err| format!("A profile for Chrome could not be made: {err}"))?;
        let env: Vec<(String, String)> = [
            ("HOME", Some(profile.0.to_string_lossy().into_owned())),
            ("PATH", Some(self.path.clone())),
            ("LANG", self.language.clone()),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some((name.to_string(), value?)))
        .collect();
        let world = self.world.clone();
        let chrome = Chrome::start(
            program,
            &closed_arguments(),
            &env,
            &profile.0,
            move |connection, event| world.hear(connection, &event),
        )
        .map_err(|err| err.to_string())?;
        chrome
            .connection()
            .call(
                None,
                "Target.setAutoAttach",
                auto_attach(),
                START_PATIENCE,
                &|| control.is_cancelled(),
            )
            .map_err(|err| err.to_string())?;
        let running = Running {
            chrome,
            _profile: profile,
        };
        self.world
            .wait(START_PATIENCE, control, |state| !state.tabs.is_empty())
            .then_some(running)
            .ok_or_else(|| "Chrome started but opened no page".into())
    }
}

/// Arguments for a Chrome whose pages reach nothing but what Socium gives
/// them. Holding requests back over the protocol is not enough: WebSockets,
/// beacons and prefetches pass it by.
fn closed_arguments() -> Vec<String> {
    [
        "--headless=new",
        // No name resolves and no address is connected to.
        "--host-resolver-rules=MAP * ~NOTFOUND",
        // WebRTC sends to addresses by itself. The similar
        // --force-webrtc-ip-handling-policy does not stop it.
        "--webrtc-ip-handling-policy=disable_non_proxied_udp",
        // A proxy of the system would resolve names in Chrome's place.
        "--no-proxy-server",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--disable-component-extensions-with-background-pages",
        "--disable-component-update",
        "--disable-default-apps",
        "--disable-extensions",
        "--disable-sync",
        "--mute-audio",
        "--password-store=basic",
        "about:blank",
    ]
    .map(String::from)
    .to_vec()
}

/// Every new page, frame and worker waits until it is set up.
fn auto_attach() -> Value {
    json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true})
}

impl World {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn forget_tabs(&self) {
        let mut state = self.lock();
        state.tabs.clear();
        state.last_activity = None;
    }

    /// Waits until `is_met`, at most `patience`. `false` when it was not.
    fn wait(
        &self,
        patience: Duration,
        control: &TaskControl,
        mut is_met: impl FnMut(&State) -> bool,
    ) -> bool {
        let deadline = Instant::now() + patience;
        let mut state = self.lock();
        loop {
            if is_met(&state) {
                return true;
            }
            if control.is_cancelled() || Instant::now() >= deadline {
                return false;
            }
            state = self
                .changed
                .wait_timeout(state, TICK)
                .unwrap_or_else(|err| err.into_inner())
                .0;
        }
    }

    /// Takes in what Chrome reports. Runs on the thread that listens to it.
    fn hear(&self, connection: &Connection, event: &Event<'_>) {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
        match event.method {
            "Target.attachedToTarget" => {
                let info = &event.params["targetInfo"];
                let session = text(&event.params["sessionId"]);
                let is_page = info["type"] == "page";
                set_up(connection, &session, is_page);
                // Only now, so what an action sends comes after the setup.
                if is_page {
                    self.lock().add_tab(text(&info["targetId"]), session);
                }
            }
            "Target.detachedFromTarget" => {
                let session = text(&event.params["sessionId"]);
                self.lock().tabs.retain(|tab| tab.session != session);
            }
            "Fetch.requestPaused" => self.answer(connection, event),
            "Page.frameStartedLoading" | "Page.frameStoppedLoading" => {
                let frame = event.params["frameId"].as_str().unwrap_or_default();
                let mut state = self.lock();
                state.last_activity = Some(Instant::now());
                // Loading counts for the whole tab: a frame's own events
                // only keep it from looking quiet.
                if let Some(tab) = state.tabs.iter_mut().find(|tab| tab.target == frame) {
                    tab.loading = event.method == "Page.frameStartedLoading";
                }
            }
            "Page.frameNavigated" => {
                let frame = &event.params["frame"]["id"];
                let mut state = self.lock();
                if let Some(tab) = state.tabs.iter_mut().find(|tab| *frame == tab.target) {
                    tab.document = text(&event.params["frame"]["loaderId"]);
                    tab.refs.clear();
                    tab.names.clear();
                }
            }
            "Page.javascriptDialogOpening" => {
                // The page stands still until it is answered.
                let kind = event.params["type"].as_str().unwrap_or("alert");
                let (accepts, answer) = match &self.lock().dialog_answer {
                    Some(answer) => (true, answer.text.clone()),
                    None => (matches!(kind, "alert" | "beforeunload"), None),
                };
                let answer = answer.unwrap_or_else(|| text(&event.params["defaultPrompt"]));
                connection.send(
                    event.session,
                    "Page.handleJavaScriptDialog",
                    json!({"accept": accepts, "promptText": answer}),
                );
                let note = format!(
                    "{kind} {:?} was {}",
                    text(&event.params["message"]),
                    if accepts { "accepted" } else { "dismissed" }
                );
                note_down(&mut self.lock().dialogs, note);
            }
            _ => return,
        }
        self.changed.notify_all();
    }

    /// Gives a page a file of the site, and refuses any other request.
    fn answer(&self, connection: &Connection, event: &Event<'_>) {
        let request = &event.params["requestId"];
        let url = event.params["request"]["url"].as_str().unwrap_or_default();
        let path = url
            .strip_prefix(ORIGIN)
            .filter(|rest| rest.starts_with('/'))
            .map(|rest| rest.split(['?', '#']).next().unwrap_or(rest));
        let site = {
            let mut state = self.lock();
            state.last_activity = Some(Instant::now());
            state.site.clone()
        };
        let Some(path) = path else {
            connection.send(
                event.session,
                "Fetch.failRequest",
                json!({"requestId": request, "errorReason": "BlockedByClient"}),
            );
            // Chrome's own parts ask for other schemes.
            if url.starts_with("http") {
                note_down(&mut self.lock().blocked, url.chars().take(200).collect());
            }
            return;
        };
        let (status, content_type, body) = match site {
            Some(site) => {
                let answer = site.answer(path);
                if let Some((file, version)) = answer.file {
                    self.lock().shown.insert(file, version);
                }
                (answer.status, answer.content_type, answer.body)
            }
            None => (
                404,
                "text/plain; charset=utf-8",
                b"No directory was chosen with browser_files".to_vec(),
            ),
        };
        connection.send(
            event.session,
            "Fetch.fulfillRequest",
            json!({
                "requestId": request,
                "responseCode": status,
                "responseHeaders": [
                    {"name": "Content-Type", "value": content_type},
                    {"name": "Cache-Control", "value": "no-store"},
                ],
                "body": base64::engine::general_purpose::STANDARD.encode(body),
            }),
        );
    }
}

/// Holds back the requests of a page, frame or worker before it runs.
fn set_up(connection: &Connection, session: &str, is_page: bool) {
    let send = |method: &str, params: Value| connection.send(Some(session), method, params);
    send("Fetch.enable", json!({"patterns": [{"urlPattern": "*"}]}));
    send("Target.setAutoAttach", auto_attach());
    if is_page {
        send("Page.enable", json!({}));
        send("DOM.enable", json!({}));
        send(
            "Emulation.setDeviceMetricsOverride",
            json!({"width": VIEWPORT.0, "height": VIEWPORT.1, "deviceScaleFactor": 1, "mobile": false}),
        );
        send(
            "Emulation.setFocusEmulationEnabled",
            json!({"enabled": true}),
        );
    }
    send("Runtime.runIfWaitingForDebugger", json!({}));
}

fn note_down(notes: &mut Vec<String>, note: String) {
    if notes.len() < MAX_NOTES && !notes.contains(&note) {
        notes.push(note);
    }
}

impl State {
    fn add_tab(&mut self, target: String, session: String) {
        self.last_tab += 1;
        self.active = self.last_tab;
        self.tabs.push(Tab {
            number: self.last_tab,
            target,
            session,
            loading: false,
            is_set_up: false,
            document: String::new(),
            refs: HashMap::new(),
            names: HashMap::new(),
            last_ref: 0,
        });
    }

    fn tab(&mut self, number: Option<u32>) -> Result<&mut Tab, ToolError> {
        let wanted = number.unwrap_or(self.active);
        let found = self.tabs.iter().position(|tab| tab.number == wanted);
        let found = match (found, number) {
            (Some(found), _) => Some(found),
            // The active one was closed: the newest takes its place.
            (None, None) => self.tabs.len().checked_sub(1),
            (None, Some(_)) => None,
        };
        let found = found.ok_or_else(|| format!("There is no tab {wanted}. Use list_tabs"))?;
        Ok(&mut self.tabs[found])
    }
}

impl Tab {
    /// The name the model uses for an element.
    fn name(&mut self, node: i64) -> u64 {
        if let Some(name) = self.names.get(&node) {
            return *name;
        }
        self.last_ref += 1;
        self.names.insert(node, self.last_ref);
        self.refs.insert(self.last_ref, node);
        self.last_ref
    }
}

/// Runs the actions of one call.
struct Driver<'a> {
    connection: Connection,
    world: &'a World,
    call: BrowserCall<'a>,
}

impl Driver<'_> {
    fn send(&self, session: Option<&str>, method: &str, params: Value) -> Result<Value, ToolError> {
        self.connection
            .call(session, method, params, CALL_PATIENCE, &|| {
                self.call.control.is_cancelled()
            })
            .map_err(|err| err.to_string().into())
    }

    /// The number and session of a tab, the active one unless named.
    fn tab(&self, number: Option<u32>) -> Result<(u32, String), ToolError> {
        let (number, session, is_set_up) = {
            let mut state = self.world.lock();
            let tab = state.tab(number)?;
            (tab.number, tab.session.clone(), tab.is_set_up)
        };
        if !is_set_up {
            // The page answers in order, so this answer comes after its
            // setup. Chrome itself goes to a URL without waiting for the
            // page, and the page then never shows it.
            self.send(Some(&session), "Runtime.runIfWaitingForDebugger", json!({}))?;
            self.world.lock().tab(Some(number))?.is_set_up = true;
        }
        Ok((number, session))
    }

    /// Waits until no page loads and nothing was asked for since a moment.
    fn settle(&self) {
        let since = Instant::now();
        self.world.wait(SETTLE, self.call.control, |state| {
            let last = state.last_activity.map_or(since, |last| last.max(since));
            !state.tabs.iter().any(|tab| tab.loading) && last.elapsed() >= QUIET
        });
    }

    fn pause(&self, duration: Duration) {
        self.world.wait(duration, self.call.control, |_| false);
    }
}
