//! The browser tools of one session (ADR 27): `browser_files` chooses the
//! workspace directory that pages come from, and `browser` opens, reads and
//! operates them in a Chrome that reaches no network, or only servers on
//! this machine.
use crate::access::{Grant, SiteAccess, SiteGrant};
use crate::chrome::{Attached, Chrome, Connection, Event};
use crate::control::TaskControl;
use crate::conversation::{OpenTab, ToolContent, ToolDefinition};
use crate::images::ImageStore;
use crate::progress::AgentProgress;
use crate::settings::{BrowserProfile, BrowserSettings, PathPatterns};
use crate::tool_error::ToolError;
use base64::Engine as _;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

mod actions;
mod attached;
mod frames;
mod keys;
mod leave;
mod logs;
mod page;
mod reach;
mod site;
#[cfg(test)]
pub(crate) mod tests;
mod upload;
mod web;
#[cfg(test)]
mod web_tests;

pub(crate) use crate::constants::{BROWSER_FILES_TOOL_NAME, BROWSER_TOOL_NAME};
pub(crate) use actions::looks_at_a_page;
use leave::{Held, InUse};
use logs::{Logs, redact};
use reach::Reach;
use site::{FileVersion, ORIGIN, Site};
use upload::{Chooser, Copies};
use web::{Decision, Sites};

/// How long a Chrome that keeps its profile may take to write it.
const CLOSE_PATIENCE: Duration = Duration::from_secs(5);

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
const NO_DOWNLOADS: &str = "a download, which is not possible here";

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
    pub(crate) tool_use_id: &'a str,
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
    /// For the workspace and this machine.
    work: Slot,
    /// `None` for a subagent.
    web: Option<Web>,
    /// What pages were given with `file_upload`.
    copies: Mutex<Copies>,
    /// Whether the next call accepts what pages ask in dialogs.
    accepts_dialogs: AtomicBool,
}

/// One Chrome at a time, and what is known of its pages.
#[derive(Default)]
struct Slot {
    world: Arc<World>,
    running: Mutex<Option<Running>>,
}

/// What pages load and which there are. Chrome's events change it.
#[derive(Default)]
struct World {
    /// Hosts that pages may connect to in every browser (`local_connect`).
    hosts: Vec<String>,
    /// Which sites the model may use; `None` where pages reach no web.
    sites: Option<Sites>,
    /// The number of the last tab, of every Chrome of the session.
    last_tab: Arc<AtomicU32>,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// Whether a call runs, so that pages move for the model.
    is_in_use: bool,
    /// Pages of the web that wait to go to another site.
    held: Vec<Held>,
    /// Sites the user allowed once, by the tab that shows them.
    leave: Vec<(u32, SiteGrant)>,
    /// The frames that run in a process of their own: by their session, that
    /// of the page or frame around them and their ID.
    frames: HashMap<String, (String, String)>,
    /// Bootstrap/explicit opens in a Chrome that Socium started.
    expects_tab: bool,
    /// Never use the URL heuristic in the user's Chrome.
    attached_mode: bool,
    /// Exactly one explicit createTarget may be in flight on this connection.
    attached_open: Option<AttachedOpen>,
    /// What the running Chrome was started for.
    reach: Reach,
    /// How many were started. One that was stopped may still be heard.
    starts: u64,
    /// The tab each session belongs to: a page's own, and those of its
    /// frames and workers.
    owners: HashMap<String, u32>,
    site: Option<Site>,
    tabs: Vec<Tab>,
    active: u32,
    /// When a page last loaded something.
    last_activity: Option<Instant>,
    /// What to tell the model with the next result.
    blocked: Vec<String>,
    dialogs: Vec<String>,
    /// How the running call accepts `confirm` and `prompt`. They are
    /// dismissed without one.
    dialog_answer: Option<Acceptance>,
    /// The last page that asked for files, while a click waits for one.
    chooser: Option<Chooser>,
    /// The workspace files pages were given, as they were then.
    shown: HashMap<PathBuf, FileVersion>,
}

#[derive(Default)]
struct AttachedOpen {
    /// The authoritative ID from the createTarget response, once received.
    target: Option<String>,
    /// (targetId, sessionId) for unclassified early attachments.
    deferred: Vec<(String, String)>,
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
    logs: Logs,
}

enum Running {
    /// One that Socium started.
    Started {
        // Before the profile, so Chrome has ended when that is given up.
        chrome: Chrome,
        profile: Profile,
    },
    /// The user's own, which goes on without Socium.
    Attached(Attached),
}

impl Running {
    fn connection(&self) -> &Connection {
        match self {
            Self::Started { chrome, .. } => chrome.connection(),
            Self::Attached(attached) => attached.connection(),
        }
    }

    fn is_running(&mut self) -> bool {
        match self {
            Self::Started { chrome, .. } => chrome.is_running(),
            Self::Attached(attached) => !attached.connection().has_ended(),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Self::Started {
            chrome,
            profile: Profile::Kept { .. },
        } = self
        {
            chrome.close(CLOSE_PATIENCE);
        }
    }
}

/// The directory of one Chrome.
enum Profile {
    /// Removed with it.
    Fresh(PathBuf),
    /// For the web, with the logins the user made in it.
    Kept {
        path: PathBuf,
        /// Held as long as this Chrome uses it.
        lock: std::fs::File,
    },
}

impl Profile {
    fn fresh(parent: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(parent)?;
        for number in 0u32.. {
            let path = parent.join(format!("browser-{}-{number}", std::process::id()));
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self::Fresh(path)),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::other("no free name"))
    }

    fn kept(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::DirBuilder::new().mode(0o700).create(path) {
            Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => return Err(err),
            _ => {}
        }
        // It holds logins: not one that others can open or that leads away.
        let found = std::fs::symlink_metadata(path)?;
        if !found.is_dir() || found.permissions().mode() & 0o077 != 0 {
            return Err(std::io::Error::other(format!(
                "{} must be a directory open to its owner only (chmod 700)",
                path.display()
            )));
        }
        let lock = std::fs::File::create(path.join("socium.lock"))?;
        lock.try_lock().map_err(|_| {
            std::io::Error::other("another Socium uses it. Turn its /browser off, or exit it")
        })?;
        Ok(Self::Kept {
            path: path.to_path_buf(),
            lock,
        })
    }

    fn path(&self) -> &Path {
        match self {
            Self::Fresh(path) | Self::Kept { path, .. } => path,
        }
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        match self {
            Self::Fresh(path) => {
                let _ = std::fs::remove_dir_all(path);
            }
            // Closing it is not enough: a process that another thread starts
            // has a copy until it runs its program, and that keeps the lock.
            Self::Kept { lock, .. } => {
                let _ = lock.unlock();
            }
        }
    }
}

/// What the Chrome for the web takes from the user's environment, to show
/// its window and let them type into it.
const DISPLAY_VARIABLES: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_TYPE",
    "DBUS_SESSION_BUS_ADDRESS",
    "XMODIFIERS",
    "GTK_IM_MODULE",
];

/// The Chrome that opens sites of the web.
struct Web {
    slot: Slot,
    /// Its own profile; `None` without a home directory.
    profile: Option<PathBuf>,
    /// Where the user's own Chrome keeps its data.
    data_dirs: Vec<PathBuf>,
    display: Vec<(String, String)>,
    /// The one to use unless the user names another.
    preferred: BrowserProfile,
    /// Whose Chrome the user turned on for this session, if any.
    used: Mutex<Option<BrowserProfile>>,
    /// Whether the model used it last.
    is_current: AtomicBool,
    #[cfg(test)]
    arguments: Vec<String>,
}

impl Web {
    fn new(
        settings: &BrowserSettings,
        env: &dyn Fn(&str) -> Option<String>,
        last_tab: Arc<AtomicU32>,
    ) -> Self {
        let mut display: Vec<(String, String)> = DISPLAY_VARIABLES
            .iter()
            .filter_map(|name| Some((name.to_string(), env(name)?)))
            .collect();
        // Its default lies in the home directory, which Chrome gets another of.
        if env("XAUTHORITY").is_none()
            && let Some(home) = env("HOME")
        {
            display.push(("XAUTHORITY".into(), format!("{home}/.Xauthority")));
        }
        Self {
            slot: Slot {
                world: Arc::new(World {
                    sites: Some(Sites::new(settings)),
                    last_tab,
                    ..World::default()
                }),
                running: Mutex::default(),
            },
            profile: crate::host::browser_profile_dir(env),
            data_dirs: crate::host::chrome_data_dirs(env),
            display,
            preferred: settings.profile,
            used: Mutex::default(),
            is_current: AtomicBool::new(false),
            #[cfg(test)]
            arguments: Vec::new(),
        }
    }

    fn used(&self) -> Option<BrowserProfile> {
        *self.used.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn is_attached(&self) -> bool {
        self.used() == Some(BrowserProfile::Attached)
    }

    fn arguments(&self) -> Vec<String> {
        let has_screen = self
            .display
            .iter()
            .any(|(name, _)| matches!(name.as_str(), "DISPLAY" | "WAYLAND_DISPLAY"));
        let mut arguments: Vec<String> = [
            "--no-first-run",
            "--no-default-browser-check",
            "--hide-crash-restore-bubble",
            "--disable-sync",
            "--password-store=basic",
            // Also refused page by page, which is all the user's Chrome gets.
            "--disable-features=Prerender2",
        ]
        .map(String::from)
        .to_vec();
        if has_screen {
            // Shows the whole page to the user, below Chrome's own bars.
            let (width, height) = VIEWPORT;
            arguments.push(format!("--window-size={width},{}", height + 100));
        } else {
            arguments.push("--headless=new".into());
        }
        #[cfg(test)]
        arguments.extend(self.arguments.iter().cloned());
        arguments.push("about:blank".into());
        arguments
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
        let work = Slot::reaching(settings.local_connect.clone());
        let web = Web::new(settings, env, work.world.last_tab.clone());
        Self {
            program,
            path,
            language: env("LANG"),
            runtime_dir,
            work,
            web: Some(web),
            copies: Mutex::default(),
            accepts_dialogs: AtomicBool::new(false),
        }
    }

    /// Whose Chrome opens the web, if the user has it on.
    pub(crate) fn web_profile(&self) -> Option<BrowserProfile> {
        self.web.as_ref()?.used()
    }

    /// The one for the web unless the user names another.
    pub(crate) fn preferred_profile(&self) -> BrowserProfile {
        self.web
            .as_ref()
            .map(|web| web.preferred)
            .unwrap_or_default()
    }

    fn web(&self) -> Option<&Web> {
        self.web.as_ref().filter(|web| web.used().is_some())
    }

    /// Refuses a URL that no answer of the user would open, before a window
    /// opens for it.
    fn refuse_never_opened(&self, url: &str) -> Result<(), ToolError> {
        let Some(web) = self.web() else {
            return Err(format!(
                "Only pages of the workspace, at {ORIGIN}/, and servers on localhost open. The user can turn the web on with /browser"
            )
            .into());
        };
        let decision = web
            .slot
            .world
            .sites
            .as_ref()
            .map(|sites| sites.decide(url, SiteAccess::Read, &|_| false));
        match decision {
            Some(Decision::Refused(why)) => Err(format!("Not opened: {why}").into()),
            _ => Ok(()),
        }
    }

    /// Lets the model use the web in the Chrome of `profile`, or ends it. A
    /// Chrome of another profile that ran for it closes, or is let go when
    /// it is the user's.
    pub(crate) fn set_web(&self, profile: Option<BrowserProfile>) -> Result<(), String> {
        let Some(web) = &self.web else {
            return Err("this agent has no browser for the web".into());
        };
        let has_place = match profile {
            None => true,
            Some(BrowserProfile::Isolated) => web.profile.is_some(),
            Some(BrowserProfile::Attached) => !web.data_dirs.is_empty(),
        };
        if !has_place {
            return Err("HOME does not say where the profile is".into());
        }
        let before = std::mem::replace(
            &mut *web.used.lock().unwrap_or_else(|err| err.into_inner()),
            profile,
        );
        if before.is_some() && before != profile {
            web.is_current.store(false, Ordering::Release);
            *web.slot
                .running
                .lock()
                .unwrap_or_else(|err| err.into_inner()) = None;
            web.slot.world.start_over(Reach::Web);
        }
        Ok(())
    }

    /// Another browser with the same settings, and no pages yet.
    pub(crate) fn separate(&self) -> Self {
        Self {
            program: self.program.clone(),
            path: self.path.clone(),
            language: self.language.clone(),
            runtime_dir: self.runtime_dir.clone(),
            work: Slot::reaching(self.work.world.hosts.clone()),
            web: None,
            copies: Mutex::default(),
            accepts_dialogs: AtomicBool::new(false),
        }
    }

    pub(crate) fn run(
        &self,
        name: &str,
        call: BrowserCall<'_>,
        on_progress: &mut dyn FnMut(AgentProgress),
    ) -> Result<ToolContent, ToolError> {
        if name == BROWSER_FILES_TOOL_NAME {
            return self.choose_site(call).map(Into::into);
        }
        let web = self.web();
        let slot = match web {
            Some(web) if web.is_current.load(Ordering::Acquire) => &web.slot,
            _ => &self.work,
        };
        let worlds: Vec<&World> = web.iter().map(|web| &*web.slot.world).collect();
        let _in_use = InUse::start(&worlds);
        actions::run(&Driver {
            browser: self,
            slot: Cell::new(slot),
            connection: RefCell::default(),
            call,
            once: RefCell::default(),
            progress: RefCell::new(on_progress),
            tab_lists: RefCell::default(),
        })
    }

    /// Whether a page was given `file` as it is now.
    pub(crate) fn has_shown(&self, file: &Path) -> bool {
        let Ok(file) = file.canonicalize() else {
            return false;
        };
        let now = std::fs::metadata(&file).ok().and_then(FileVersion::of);
        now.is_some() && self.work.world.lock().shown.get(&file).copied() == now
    }

    fn choose_site(&self, call: BrowserCall<'_>) -> Result<String, ToolError> {
        // Offered where the provider's own tool stands for `browser`, which
        // has no action for it.
        let accepts = call.input["accept_dialogs"].as_bool();
        if let Some(accepts) = accepts {
            self.accepts_dialogs.store(accepts, Ordering::Release);
        }
        let Some(directory) = call.input["directory"].as_str() else {
            return match accepts {
                Some(true) => Ok("Dialogs of pages are accepted in your next browser calls, until their results.".into()),
                Some(false) => Ok("Dialogs of pages are dismissed.".into()),
                None => Err("browser_files needs directory".into()),
            };
        };
        let site = Site::open(call.workspace_root, directory, call.sensitive)?;
        let has_index = site.answer("/").status == 200;
        self.work.world.lock().site = Some(site);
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

    /// The connection to the Chrome of `slot` with `reach`, started if none
    /// runs. What it reaches is fixed when it starts, so another reach takes
    /// a new one.
    fn connection(
        &self,
        slot: &Slot,
        reach: Reach,
        control: &TaskControl,
    ) -> Result<Connection, ToolError> {
        let mut running = slot.running.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(running) = running.as_mut()
            && slot.world.lock().reach == reach
            && running.is_running()
        {
            let connection = running.connection().clone();
            // The user may have closed every tab of Socium in their Chrome.
            if matches!(running, Running::Attached(_)) && slot.world.lock().tabs.is_empty() {
                attached::open_tab(&slot.world, &connection, control)?;
            }
            return Ok(connection);
        }
        // One that crashed takes its tabs with it.
        *running = None;
        slot.world.start_over(reach);
        let users = self
            .web()
            .filter(|web| reach == Reach::Web && web.is_attached());
        let started = match users {
            Some(web) => attached::attach(&slot.world, &web.data_dirs, control)?,
            None => self.start(&slot.world, reach, control)?,
        };
        let connection = started.connection().clone();
        *running = Some(started);
        Ok(connection)
    }

    fn start(
        &self,
        world: &Arc<World>,
        reach: Reach,
        control: &TaskControl,
    ) -> Result<Running, ToolError> {
        let program = self.program.as_ref().ok_or(
            "Chrome was not found. Install Google Chrome or Chromium, or name it as browser.program in config.toml",
        )?;
        let web = self.web.as_ref().filter(|_| reach == Reach::Web);
        let kept = web.and_then(|web| web.profile.as_deref());
        let profile = match kept {
            Some(path) => Profile::kept(path),
            None => Profile::fresh(&self.runtime_dir),
        }
        .map_err(|err| format!("Chrome's profile cannot be used: {err}"))?;
        let mut env: Vec<(String, String)> = [
            ("HOME", Some(profile.path().to_string_lossy().into_owned())),
            ("PATH", Some(self.path.clone())),
            ("LANG", self.language.clone()),
            // Without it, or with LANG unset, Chrome opens no file whose
            // name is not ASCII, and a page gets it empty.
            ("LC_CTYPE", Some("C.UTF-8".into())),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some((name.to_string(), value?)))
        .collect();
        let arguments = match web {
            Some(web) => {
                env.extend(web.display.iter().cloned());
                web.arguments()
            }
            None => closed_arguments(&reach.resolver_rules(&world.hosts)),
        };
        let this_start = {
            let mut state = world.lock();
            state.expects_tab = true;
            state.starts
        };
        let hearing = world.clone();
        let chrome = Chrome::start(
            program,
            &arguments,
            &env,
            profile.path(),
            move |connection, event| {
                hearing.hear(connection, &event, this_start);
            },
        )
        .map_err(|err| err.to_string())?;
        let running = Running::Started { chrome, profile };
        // Files a page sends stay out: nothing here looks at them.
        let no_downloads = json!({"behavior": "deny"});
        let watch = match web {
            Some(_) => auto_attach_pages(),
            None => auto_attach(),
        };
        for (method, params) in [
            ("Browser.setDownloadBehavior", no_downloads),
            ("Target.setAutoAttach", watch),
        ] {
            running
                .connection()
                .call(None, method, params, START_PATIENCE, &|| {
                    control.is_cancelled()
                })
                .map_err(|err| err.to_string())?;
        }
        world
            .wait(START_PATIENCE, control, |state| !state.tabs.is_empty())
            .then_some(running)
            .ok_or_else(|| "Chrome started but opened no page".into())
    }
}

impl Slot {
    fn reaching(hosts: Vec<String>) -> Self {
        Self {
            world: Arc::new(World {
                hosts,
                ..World::default()
            }),
            running: Mutex::default(),
        }
    }
}

/// Arguments for a Chrome whose pages reach nothing but what Socium gives
/// them and the hosts `resolver_rules` leave out. Holding requests back over
/// the protocol is not enough: WebSockets, beacons and prefetches pass it by.
fn closed_arguments(resolver_rules: &str) -> Vec<String> {
    let resolver_rules = format!("--host-resolver-rules={resolver_rules}");
    [
        "--headless=new",
        // No other name resolves and no other address is connected to.
        &resolver_rules,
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
        // Chrome would ask before a page connects to a private address, and
        // without a window that is a no. The rules above decide it here.
        "--disable-features=LocalNetworkAccessChecks",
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

/// The same for a whole browser of the web, whose extensions and workers are
/// not Socium's. A page reports its own frames and workers.
fn auto_attach_pages() -> Value {
    let mut params = auto_attach();
    params["filter"] = json!([{"type": "page"}]);
    params
}

impl World {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Before a Chrome with `reach` starts: the tabs of the last are gone.
    fn start_over(&self, reach: Reach) {
        let mut state = self.lock();
        state.reach = reach;
        state.starts += 1;
        state.expects_tab = false;
        state.attached_mode = false;
        // The old connection has ended (or is being dropped), releasing its sessions.
        state.attached_open = None;
        state.tabs.clear();
        state.owners.clear();
        state.frames.clear();
        state.held.clear();
        state.leave.clear();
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

    /// Adopt a confirmed page. Keep the state lock through setup and registration
    /// so a listener cannot observe an unregistered page after it is resumed.
    fn adopt_page(
        &self,
        state: &mut State,
        connection: &Connection,
        target: String,
        session: String,
    ) {
        set_up(connection, &session, true, self.sites.is_some());
        state.expects_tab = false;
        let number = self.last_tab.fetch_add(1, Ordering::Relaxed) + 1;
        state.add_tab(number, target, session);
    }

    /// Correlate the response with every early attachment, not the first blank page.
    fn complete_attached_open(
        &self,
        connection: &Connection,
        starts: u64,
        target: &str,
        patience: Duration,
        control: &TaskControl,
    ) -> Result<(), ToolError> {
        let mut state = self.lock();
        if state.starts != starts {
            return Err("Chrome changed while opening a tab".into());
        }
        let open = state.attached_open.as_mut().ok_or("No pending tab open")?;
        open.target = Some(target.to_string());
        let deferred = std::mem::take(&mut open.deferred);
        for (candidate, session) in deferred {
            if candidate == target && !state.tabs.iter().any(|tab| tab.target == target) {
                self.adopt_page(&mut state, connection, candidate, session);
            } else if !state.tabs.iter().any(|tab| tab.session == session) {
                let_go(connection, &session);
            }
        }
        self.changed.notify_all();

        // Wait and clear the expectation under the same lock, including when
        // the attachment never arrives. A late event cannot adopt a page
        // after the operation has failed, or satisfy the next operation.
        let deadline = Instant::now() + patience;
        let result = loop {
            if state.starts != starts {
                return Err("Chrome changed while opening a tab".into());
            }
            if state.tabs.iter().any(|tab| tab.target == target) {
                break Ok(());
            }
            if control.is_cancelled() || Instant::now() >= deadline {
                break Err("Chrome opened no tab for Socium".into());
            }
            state = self
                .changed
                .wait_timeout(state, TICK)
                .unwrap_or_else(|err| err.into_inner())
                .0;
        };
        state.attached_open = None;
        self.changed.notify_all();
        result
    }

    /// If createTarget did not give an ID, release every unclassified session.
    fn abort_attached_open(&self, connection: &Connection, starts: u64) {
        let mut state = self.lock();
        if state.starts == starts
            && let Some(open) = state.attached_open.take()
        {
            for (_, session) in open.deferred {
                let_go(connection, &session);
            }
            self.changed.notify_all();
        }
    }

    /// Takes in what Chrome reports. Runs on the thread that listens to it.
    fn hear(&self, connection: &Connection, event: &Event<'_>, starts: u64) {
        if self.lock().starts != starts {
            return;
        }
        let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
        match event.method {
            "Target.attachedToTarget" => {
                let info = &event.params["targetInfo"];
                let session = text(&event.params["sessionId"]);
                let is_page = info["type"] == "page";
                let mut state = self.lock();
                // Check the connection generation under the same lock as ownership.
                if state.starts != starts {
                    return;
                }
                if is_page {
                    let target = text(&info["targetId"]);
                    if state.attached_mode {
                        // Repeated notifications must not add a second Tab for the same target.
                        if state.tabs.iter().any(|tab| tab.session == session) {
                            return;
                        }
                        if state.tabs.iter().any(|tab| tab.target == target) {
                            let_go(connection, &session);
                            return;
                        }
                    }
                    if self.sites.is_some() && !state.is_own(info) {
                        if state.attached_mode
                            && info["openerId"].as_str().is_none()
                            && !target.is_empty()
                            && !session.is_empty()
                            && let Some(open) = state.attached_open.as_mut()
                            && open.target.is_none()
                        {
                            // The create response may follow this event. Do not enable
                            // any domains or resume this candidate until correlation.
                            if !open.deferred.iter().any(|(_, seen)| seen == &session) {
                                open.deferred.push((target, session));
                            }
                            self.changed.notify_all();
                        } else {
                            let_go(connection, &session);
                        }
                        return;
                    }
                    self.adopt_page(&mut state, connection, target, session);
                } else {
                    set_up(connection, &session, false, self.sites.is_some());
                    let Some(parent) = event.session else {
                        return;
                    };
                    let is_frame = info["type"] == "iframe";
                    if is_frame {
                        let frame = (parent.to_string(), text(&info["targetId"]));
                        state.frames.insert(session.clone(), frame);
                    }
                    // What a frame of another site logs is not the page's.
                    if let Some(owner) = state.owners.get(parent).copied()
                        && !(is_frame && self.sites.is_some())
                    {
                        state.owners.insert(session, owner);
                    }
                }
            }
            "Target.detachedFromTarget" => {
                let session = text(&event.params["sessionId"]);
                let mut state = self.lock();
                if state.starts != starts {
                    return;
                }
                if let Some(open) = state.attached_open.as_mut() {
                    open.deferred.retain(|(_, candidate)| candidate != &session);
                }
                state.tabs.retain(|tab| tab.session != session);
                state.held.retain(|held| held.session != session);
                state.owners.remove(&session);
                state.frames.remove(&session);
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
                    let number = tab.number;
                    let origin = reqwest::Url::parse(&text(&event.params["frame"]["url"]))
                        .map(|url| url.origin().ascii_serialization())
                        .unwrap_or_default();
                    // Leave for one page ends where it goes to another site.
                    state
                        .leave
                        .retain(|(tab, grant)| *tab != number || grant.origin == origin);
                }
            }
            "Page.downloadWillBegin" if self.sites.is_some() => {
                // One that asked no server, such as of a blob.
                connection.send(
                    None,
                    "Browser.cancelDownload",
                    json!({"guid": event.params["guid"]}),
                );
                note_down(&mut self.lock().blocked, NO_DOWNLOADS.into());
            }
            "Page.fileChooserOpened" => {
                let frame = &event.params["frameId"];
                let mut state = self.lock();
                // A frame's is not of the page that the user is asked about.
                if state.tabs.iter().any(|tab| *frame == tab.target) {
                    state.chooser = Some(Chooser {
                        session: event.session.unwrap_or_default().into(),
                        node: event.params["backendNodeId"].as_i64(),
                    });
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
            method => {
                let session = event.session.unwrap_or_default();
                let mut state = self.lock();
                let owner = state.owners.get(session).copied();
                if let Some(tab) = state.tabs.iter_mut().find(|tab| owner == Some(tab.number)) {
                    tab.logs.hear(method, event.params);
                }
                return;
            }
        }
        self.changed.notify_all();
    }

    /// Gives a page a file of the site, lets a request to where it may
    /// connect go on, and refuses any other.
    fn answer(&self, connection: &Connection, event: &Event<'_>) {
        let request = &event.params["requestId"];
        let url = event.params["request"]["url"].as_str().unwrap_or_default();
        let (site, reach) = {
            let mut state = self.lock();
            state.last_activity = Some(Instant::now());
            (state.site.clone(), state.reach)
        };
        let go_on = || {
            connection.send(
                event.session,
                "Fetch.continueRequest",
                json!({"requestId": request}),
            );
        };
        let refuse = |note: String| {
            connection.send(
                event.session,
                "Fetch.failRequest",
                json!({"requestId": request, "errorReason": "BlockedByClient"}),
            );
            note_down(&mut self.lock().blocked, note);
        };
        let shown_url = || redact(&url.chars().take(200).collect::<String>());
        // A request that was let go comes back with its response.
        let has_response = ["responseStatusCode", "responseErrorReason"]
            .iter()
            .any(|field| !event.params[*field].is_null());
        if has_response {
            if reach::is_from_gateway(&event.params["responseHeaders"]) {
                refuse(format!("{} (Socium's own gateway)", shown_url()));
            } else if self.sites.is_some() && attached::is_download(event.params) {
                // In the user's Chrome, only this keeps it out of theirs. The
                // page before it stays.
                connection.send(
                    event.session,
                    "Fetch.failRequest",
                    json!({"requestId": request, "errorReason": "Aborted"}),
                );
                let note = format!("{} ({NO_DOWNLOADS})", shown_url());
                note_down(&mut self.lock().blocked, note);
            } else {
                go_on();
            }
            return;
        }
        if let Some(sites) = &self.sites {
            let mut state = self.lock();
            let session = event.session.unwrap_or_default();
            let tab = state
                .tabs
                .iter()
                .find(|tab| tab.session == session && event.params["frameId"] == tab.target)
                .map(|tab| tab.number);
            // Frames are shown, and covered where the model looks.
            let Some(tab) = tab else {
                drop(state);
                return go_on();
            };
            let leave = state.leave_in(Some(tab));
            let decision = sites.decide(url, SiteAccess::Read, &|grant| {
                crate::access::grants_cover(&leave, grant)
            });
            match decision {
                Decision::Ask(_) if state.is_in_use => state.held.push(Held {
                    tab,
                    session: session.to_string(),
                    request: request.as_str().unwrap_or_default().to_string(),
                    method: event.params["request"]["method"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    url: url.to_string(),
                }),
                Decision::Allowed | Decision::Ask(_) => {
                    drop(state);
                    go_on();
                }
                Decision::Refused(why) => {
                    drop(state);
                    refuse(format!("{} ({why})", shown_url()));
                }
            }
            return;
        }
        let path = url
            .strip_prefix(ORIGIN)
            .filter(|rest| reach == Reach::Workspace && rest.starts_with('/'))
            .map(|rest| rest.split(['?', '#']).next().unwrap_or(rest));
        let Some(path) = path else {
            if reach.allows(url, &self.hosts) {
                go_on();
            } else if url.starts_with("http") {
                refuse(shown_url());
            } else {
                // Chrome's own parts ask for other schemes.
                connection.send(
                    event.session,
                    "Fetch.failRequest",
                    json!({"requestId": request, "errorReason": "BlockedByClient"}),
                );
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

/// Release one unowned session without enabling any page domains.
fn let_go(connection: &Connection, session: &str) {
    connection.send(Some(session), "Runtime.runIfWaitingForDebugger", json!({}));
    connection.send(
        None,
        "Target.detachFromTarget",
        json!({"sessionId": session}),
    );
}

/// Holds back the requests of a page, frame or worker before it runs. In a
/// page of the web, only those that open a document.
fn set_up(connection: &Connection, session: &str, is_page: bool, is_web: bool) {
    let send = |method: &str, params: Value| connection.send(Some(session), method, params);
    // Before a request goes out, and before a page gets its response.
    let patterns = ["Request", "Response"].map(|stage| {
        let mut pattern = json!({"requestStage": stage});
        if is_web {
            pattern["resourceType"] = "Document".into();
        }
        pattern
    });
    send("Fetch.enable", json!({"patterns": patterns}));
    send("Target.setAutoAttach", auto_attach());
    for domain in ["Runtime", "Log", "Network"] {
        send(&format!("{domain}.enable"), json!({}));
    }
    if is_page {
        send("Page.enable", json!({}));
        send("DOM.enable", json!({}));
        if is_web {
            // A page made ahead would be of a site nobody was asked about.
            send("Page.setPrerenderingAllowed", json!({"isAllowed": false}));
        }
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
    /// Whether a new page is Socium's: one it opened, or one its pages did.
    fn is_own(&self, info: &Value) -> bool {
        let opener = info["openerId"].as_str();
        if opener.is_some_and(|opener| self.tabs.iter().any(|tab| tab.target == opener)) {
            return true;
        }
        if self.attached_mode {
            return info["targetId"].as_str().is_some_and(|target| {
                self.attached_open
                    .as_ref()
                    .and_then(|open| open.target.as_deref())
                    == Some(target)
            });
        }
        opener.is_none() && self.expects_tab && info["url"] == "about:blank"
    }

    /// What the user allowed once for the page in `tab`.
    fn leave_in(&self, tab: Option<u32>) -> Vec<Grant> {
        self.leave
            .iter()
            .filter(|(own, _)| Some(*own) == tab)
            .map(|(_, grant)| Grant::Site(grant.clone()))
            .collect()
    }

    /// The IDs of the frames directly in the page of `session` that run in a
    /// process of their own.
    fn frames_of(&self, session: &str) -> Vec<String> {
        self.frames
            .values()
            .filter(|(parent, _)| parent == session)
            .map(|(_, id)| id.clone())
            .collect()
    }

    fn add_tab(&mut self, number: u32, target: String, session: String) {
        self.active = number;
        self.owners.insert(session.clone(), number);
        self.tabs.push(Tab {
            number,
            target,
            session,
            loading: false,
            is_set_up: false,
            document: String::new(),
            refs: HashMap::new(),
            names: HashMap::new(),
            last_ref: 0,
            logs: Logs::default(),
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
    browser: &'a BrowserControl,
    slot: Cell<&'a Slot>,
    /// Another one once a navigation needs another browser.
    /// `None` until an action needs one, which may start Chrome.
    connection: RefCell<Option<Connection>>,
    call: BrowserCall<'a>,
    /// Sites the user allowed for this call alone.
    once: RefCell<Vec<SiteGrant>>,
    progress: RefCell<&'a mut dyn FnMut(AgentProgress)>,
    /// The open tabs after each action that lists them.
    tab_lists: RefCell<Vec<Vec<OpenTab>>>,
}

impl<'a> Driver<'a> {
    /// The pages of the Chrome in use.
    fn world(&self) -> &'a World {
        &self.slot.get().world
    }

    fn send(&self, session: Option<&str>, method: &str, params: Value) -> Result<Value, ToolError> {
        self.connect()?
            .call(session, method, params, CALL_PATIENCE, &|| {
                // A page that waits to go elsewhere does not answer.
                self.answer_held();
                self.call.control.is_cancelled()
            })
            .map_err(|err| err.to_string().into())
    }

    /// The connection to the Chrome in use, which starts if none runs.
    fn connect(&self) -> Result<Connection, ToolError> {
        if let Some(connection) = &*self.connection.borrow() {
            return Ok(connection.clone());
        }
        let reach = match self.is_web() {
            true => Reach::Web,
            false => self.world().lock().reach,
        };
        let connection = self
            .browser
            .connection(self.slot.get(), reach, self.call.control)?;
        self.connection.replace(Some(connection.clone()));
        Ok(connection)
    }

    fn is_web(&self) -> bool {
        self.world().sites.is_some()
    }

    /// Changes to the browser that opens pages with `reach`. `true` when it
    /// had to start anew, which took its tabs.
    fn change_browser(&self, reach: Reach) -> Result<bool, ToolError> {
        let web = self.browser.web();
        let slot = match reach {
            Reach::Web => {
                &web.ok_or("The web is off. The user can turn it on with /browser")?
                    .slot
            }
            Reach::Workspace | Reach::Localhost => &self.browser.work,
        };
        let had_tabs = {
            let state = slot.world.lock();
            state.reach != reach && !state.tabs.is_empty()
        };
        let connection = self.browser.connection(slot, reach, self.call.control)?;
        self.connection.replace(Some(connection));
        // What the call says about dialogs holds in either browser.
        let answer = self.world().lock().dialog_answer.take();
        self.slot.set(slot);
        self.world().lock().dialog_answer = answer;
        if let Some(web) = web {
            web.is_current.store(reach == Reach::Web, Ordering::Release);
        }
        Ok(had_tabs)
    }

    /// Changes to the browser that has tab `number`, if another one does.
    fn follow_tab(&self, number: Option<u32>) -> Result<(), ToolError> {
        let has = |world: &World| {
            let state = world.lock();
            state
                .tabs
                .iter()
                .any(|tab| Some(tab.number) == number)
                .then_some(state.reach)
        };
        if number.is_none() || has(self.world()).is_some() {
            return Ok(());
        }
        let others = [
            Some(&self.browser.work),
            self.browser.web().map(|web| &web.slot),
        ];
        match others
            .into_iter()
            .flatten()
            .find_map(|slot| has(&slot.world))
        {
            Some(reach) => self.change_browser(reach).map(|_| ()),
            None => Ok(()),
        }
    }

    /// The number and session of a tab, the active one unless named.
    fn tab(&self, number: Option<u32>) -> Result<(u32, String), ToolError> {
        let (number, session, is_set_up) = {
            let mut state = self.world().lock();
            let tab = state.tab(number)?;
            (tab.number, tab.session.clone(), tab.is_set_up)
        };
        if !is_set_up {
            // The page answers in order, so this answer comes after its
            // setup. Chrome itself goes to a URL without waiting for the
            // page, and the page then never shows it.
            self.send(Some(&session), "Runtime.runIfWaitingForDebugger", json!({}))?;
            self.world().lock().tab(Some(number))?.is_set_up = true;
        }
        Ok((number, session))
    }

    /// Waits until no page loads and nothing was asked for since a moment.
    fn settle(&self) {
        let since = Instant::now();
        self.wait(SETTLE, |state| {
            let last = state.last_activity.map_or(since, |last| last.max(since));
            !state.tabs.iter().any(|tab| tab.loading) && last.elapsed() >= QUIET
        });
    }

    fn pause(&self, duration: Duration) {
        self.wait(duration, |_| false);
    }
}
