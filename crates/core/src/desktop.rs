//! Desktop control for one session (ADR 28): the `computer` and
//! `computer_app` tools, which application the user allowed, and when to
//! stop. `computer` does the seeing and the input; it asks this module
//! before each one.
use crate::access::{AppGrant, Grant};
use crate::computer::x11::{
    AppWindow, Desktop, Selection, SelectionOwner, UserInput, UserInputWatch, parent_process,
};
use crate::computer::{Access, App, DesktopError, Guard, View};
use crate::constants::COMPUTER_TOOL_NAME;
use crate::control::TaskControl;
use crate::conversation::{ImageRef, ToolContent, ToolDefinition};
use crate::images::ImageStore;
use crate::progress::AgentProgress;
use crate::settings::ComputerSettings;
use crate::tool_error::ToolError;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

mod actions;
mod apps;
mod programs;
#[cfg(test)]
mod tests;

use apps::Catalog;

pub(crate) const COMPUTER_APP_TOOL_NAME: &str = "computer_app";

/// How long the user's own input must rest before the model's goes on.
const USER_RESTS: Duration = Duration::from_secs(1);
/// How long to wait for that.
const USER_PATIENCE: Duration = Duration::from_secs(60);
const ANSWER_KEY_RISES: Duration = Duration::from_millis(300);
/// How often a wait looks for a cancellation.
const TICK: Duration = Duration::from_millis(100);

pub(crate) fn is_desktop_tool(name: &str) -> bool {
    matches!(name, COMPUTER_TOOL_NAME | COMPUTER_APP_TOOL_NAME)
}

pub(crate) fn tool_definitions() -> [ToolDefinition; 2] {
    [actions::definition(), programs::definition()]
}

/// Desktop control, from when the user turns it on until it is dropped.
pub(crate) struct DesktopControl {
    /// Before `state`, so no report arrives for a desktop that is gone.
    _watch: UserInputWatch,
    interrupts: Arc<Interrupts>,
    state: Mutex<State>,
    catalog: Catalog,
    env: programs::HostEnv,
    lock_path: PathBuf,
    /// Whether the user's screen is locked now.
    is_screen_locked: Box<dyn Fn() -> bool + Send + Sync>,
}

struct State {
    desktop: Desktop,
    /// The place of the screen shown in `Desktop::screens`.
    screen: usize,
    /// The last whole screenshot, whose pixels coordinates name.
    view: Option<View>,
    started: Vec<programs::Started>,
    /// Held from the first use on: one session at a time drives the
    /// machine's desktop.
    lock: Option<crate::state::WorkspaceLock>,
}

/// One call of a desktop tool.
#[derive(Clone, Copy)]
pub(crate) struct DesktopCall<'a> {
    pub(crate) workspace_root: &'a Path,
    pub(crate) tool_use_id: &'a str,
    pub(crate) input: &'a Value,
    pub(crate) control: &'a TaskControl,
    pub(crate) images: &'a ImageStore,
}

impl DesktopControl {
    /// Connects to the X display that `env` names. `Err` says why the
    /// desktop cannot be used.
    pub(crate) fn start(
        settings: &ComputerSettings,
        workspace_root: &Path,
        env: &dyn Fn(&str) -> Option<String>,
        control: &TaskControl,
    ) -> Result<Self, String> {
        if env("XDG_SESSION_TYPE").as_deref() == Some("wayland") || env("WAYLAND_DISPLAY").is_some()
        {
            return Err("Desktop control needs an X11 session, and this one is Wayland. Choose an X11 (Xorg) session when you log in".into());
        }
        let Some(display) = env("DISPLAY").filter(|display| !display.is_empty()) else {
            return Err("There is no X11 display: DISPLAY is not set".into());
        };
        let failed = |err: DesktopError| err.to_string();
        let desktop = Desktop::connect(Some(&display)).map_err(failed)?;
        let interrupts = Arc::new(Interrupts {
            control: control.clone(),
            touch: Mutex::default(),
            changed: Condvar::new(),
        });
        let (reported, lost) = (interrupts.clone(), interrupts.clone());
        let watch = UserInputWatch::start(
            Some(&display),
            move |input| reported.report(input),
            move || lost.lose(),
        )
        .map_err(failed)?;
        let workspace = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        let env = programs::HostEnv::read(env, &workspace);
        let catalog = Catalog::read(&env.data_dirs, &env.path, &workspace, settings.clone());
        let lock_path = env.lock_path()?;
        let is_screen_locked = Box::new(env.screen_lock());
        Ok(Self {
            _watch: watch,
            interrupts,
            state: Mutex::new(State {
                desktop,
                screen: 0,
                view: None,
                started: Vec::new(),
                lock: None,
            }),
            catalog,
            env,
            lock_path,
            is_screen_locked,
        })
    }

    /// Runs `name`, asking the user about each application it needs.
    pub(crate) fn run(
        &self,
        name: &str,
        call: DesktopCall<'_>,
        on_progress: &mut dyn FnMut(AgentProgress),
    ) -> Result<ToolContent, ToolError> {
        let mut state = self.lock_state();
        if state.lock.is_none() {
            let lock = crate::state::lock_file(
                self.lock_path.clone(),
                "The desktop",
                "turn it off there with /computer off, or exit it",
            )
            .map_err(|err| err.to_string())?;
            state.lock = Some(lock);
        }
        self.interrupts.arm(true);
        let turn = Turn {
            session: self,
            call,
            once: RefCell::default(),
            since: Cell::new(Instant::now()),
            surroundings: Surroundings::of(&state.desktop).map_err(|err| err.to_string())?,
        };
        turn.refuse_locked_screen()?;
        turn.wait_for_user()?;
        match name {
            COMPUTER_TOOL_NAME => actions::run(&turn, &mut state, on_progress),
            _ => programs::run(&turn, &mut state, on_progress),
        }
    }

    /// Releases what is held down. The user's Escape is their own again.
    fn end_turn(&self) {
        self.interrupts.arm(false);
        self.lock_state().desktop.let_go();
    }

    fn lock_state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }
}

/// A turn that may use the desktop, until it is dropped.
pub(crate) struct DesktopTurn(pub(crate) Arc<DesktopControl>);

impl Drop for DesktopTurn {
    fn drop(&mut self) {
        self.0.end_turn();
    }
}

/// What the user does while the model works.
struct Interrupts {
    control: TaskControl,
    touch: Mutex<Touch>,
    changed: Condvar,
}

#[derive(Default)]
struct Touch {
    /// The model has the desktop, so Escape stops it.
    armed: bool,
    last: Option<Instant>,
    lost: bool,
}

impl Interrupts {
    fn touch(&self) -> MutexGuard<'_, Touch> {
        self.touch.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn report(&self, input: UserInput) {
        let mut touch = self.touch();
        touch.last = Some(Instant::now());
        let stops = touch.armed && input == UserInput::Escape;
        drop(touch);
        self.changed.notify_all();
        // While another tool asks, Escape answers it.
        if stops && !self.control.is_asking() {
            self.control.cancel();
        }
    }

    fn lose(&self) {
        self.touch().lost = true;
        self.changed.notify_all();
    }

    fn arm(&self, armed: bool) {
        self.touch().armed = armed;
    }

    /// Waits `duration`, less when the turn is cancelled or the display
    /// goes away.
    fn pause(&self, duration: Duration) {
        let end = Instant::now() + duration;
        let mut touch = self.touch();
        while !touch.lost && !self.control.is_cancelled() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            touch = self
                .changed
                .wait_timeout(touch, left.min(TICK))
                .unwrap_or_else(|err| err.into_inner())
                .0;
        }
    }
}

/// Which windows the model must never see or touch: the terminal Socium
/// runs in, where its approvals are answered.
struct Surroundings {
    ancestors: BTreeSet<u32>,
    /// No window belongs to an ancestor, as under tmux, so any terminal may
    /// be the one.
    any_terminal: bool,
}

impl Surroundings {
    fn of(desktop: &Desktop) -> Result<Self, DesktopError> {
        let mut ancestors = BTreeSet::new();
        let mut pid = std::process::id();
        while let Some(parent) = parent_process(pid).filter(|parent| *parent > 1) {
            if !ancestors.insert(parent) {
                break;
            }
            pid = parent;
        }
        let any_terminal = !desktop
            .windows()?
            .iter()
            .any(|window| ancestors.contains(&window.app.pid));
        Ok(Self {
            ancestors,
            any_terminal,
        })
    }
}

/// One tool call while it runs, which also decides each input.
struct Turn<'a> {
    session: &'a DesktopControl,
    call: DesktopCall<'a>,
    /// Applications allowed for this call alone.
    once: RefCell<Vec<AppGrant>>,
    /// The user's input after this stops the call.
    since: Cell<Instant>,
    surroundings: Surroundings,
}

impl Guard for Turn<'_> {
    fn access(&self, app: &App) -> Access {
        if self.refusal(app).is_some() || !self.is_allowed(app) {
            return Access::Hidden;
        }
        self.session.catalog.kind(app).limit()
    }

    fn stop_reason(&self) -> Option<String> {
        if self.call.control.is_cancelled() {
            return Some("the turn was cancelled".into());
        }
        let touch = self.session.interrupts.touch();
        if touch.lost {
            return Some("the display went away".into());
        }
        touch.last.filter(|last| *last > self.since.get()).map(|_| {
            "the user moved the mouse or typed. Take a screenshot before you go on, since things may have changed".into()
        })
    }
}

/// Decides what the picture of a question shows. It never takes input.
struct Revealing<'a> {
    turn: &'a Turn<'a>,
    asked: Option<&'a App>,
}

impl Guard for Revealing<'_> {
    fn access(&self, app: &App) -> Access {
        if self.asked == Some(app) && self.turn.refusal(app).is_none() {
            Access::View
        } else {
            self.turn.access(app).min(Access::View)
        }
    }
}

impl Turn<'_> {
    /// Why `app` can never be used, whatever the user answers.
    fn refusal(&self, app: &App) -> Option<String> {
        let own = self.surroundings.ancestors.contains(&app.pid);
        if own {
            return Some(format!(
                "`{}` is the terminal Socium runs in, which the model may not use",
                app.name()
            ));
        }
        if self.surroundings.any_terminal && self.session.catalog.kind(app) == apps::Kind::Terminal
        {
            return Some(format!(
                "`{}` may be the terminal Socium runs in, which the model may not use",
                app.name()
            ));
        }
        self.session.catalog.is_denied(app).then(|| {
            format!(
                "`{}` is denied by computer.deny_apps in Socium's config.toml; do not retry it",
                app.name()
            )
        })
    }

    fn is_allowed(&self, app: &App) -> bool {
        let grant = apps::grant_for(app);
        self.session.catalog.is_allowed(app)
            || self.once.borrow().contains(&grant)
            || self.call.control.is_granted(&Grant::App(grant))
    }

    /// Lets the model use `app` as far as `needed`, asking the user when
    /// nothing allows it yet. Returns whether it asked, which moves the
    /// focus to wherever the user answered.
    fn require(
        &self,
        state: &State,
        app: &App,
        needed: Access,
        on_progress: &mut dyn FnMut(AgentProgress),
    ) -> Result<bool, ToolError> {
        if let Some(reason) = self.refusal(app) {
            return Err(reason.into());
        }
        let kind = self.session.catalog.kind(app);
        if kind.limit() < needed {
            return Err(format!(
                "`{}` does not take this input. {}",
                app.name(),
                kind.permits()
            )
            .into());
        }
        if self.is_allowed(app) {
            return Ok(false);
        }
        let grant = apps::grant_for(app);
        let mut reason = format!(
            "The model wants to use `{}` on your desktop ({}).",
            app.name(),
            app.executable.display()
        );
        if grant.pid.is_some() {
            reason.push_str(" This program runs other programs' code, so the permission covers only this running one.");
        }
        self.ask(
            &reason,
            kind.permits(),
            None,
            Some(Grant::App(grant.clone())),
            self.picture(state, Some(app)),
            on_progress,
        )?;
        self.once.borrow_mut().push(grant);
        Ok(true)
    }

    /// The screen for a user who answers from another device. It also shows
    /// `asked`, the application the question is about, which the model may
    /// not see yet. Without it, the question still says what it is about.
    fn picture(&self, state: &State, asked: Option<&App>) -> Option<ImageRef> {
        if !self.call.control.wants_approval_images() {
            return None;
        }
        let guard = Revealing { turn: self, asked };
        let png = actions::screenshot(state, &guard).ok()?;
        self.call.images.save_question(&png).ok()
    }

    /// Asks the user. Meanwhile nothing is sent to the desktop, and their
    /// keys are the answer, not an interruption.
    fn ask(
        &self,
        reason: &str,
        permissions: &str,
        review: Option<&str>,
        grant: Option<Grant>,
        picture: Option<ImageRef>,
        on_progress: &mut dyn FnMut(AgentProgress),
    ) -> Result<(), ToolError> {
        let interrupts = &self.session.interrupts;
        interrupts.arm(false);
        let tool = if self.call.input.get("actions").is_some() {
            COMPUTER_TOOL_NAME
        } else {
            COMPUTER_APP_TOOL_NAME
        };
        let request = json!({
            "workspace": self.call.workspace_root,
            "tool_call_id": self.call.tool_use_id,
            "arguments": crate::providers::computer::portable_input(tool, self.call.input),
            "reason": reason,
            "permissions": format!("Outside the sandbox, on your desktop. {permissions}"),
            "review": review,
        });
        let approved = self
            .call
            .control
            .approve(tool, &request, grant, &mut |mut event| {
                if let AgentProgress::ApprovalRequested { image, .. } = &mut event {
                    image.clone_from(&picture);
                }
                on_progress(event);
            });
        if let Some(picture) = &picture {
            self.call.images.remove_question(picture);
        }
        // The key that answered is still on its way up.
        interrupts.pause(ANSWER_KEY_RISES);
        interrupts.touch().last = None;
        self.since.set(Instant::now());
        interrupts.arm(true);
        if approved {
            // They may have answered from another device.
            self.refuse_locked_screen()
        } else {
            Err("Denied by the user. Do not ask for the same again; ask the user how to proceed if it is needed.".into())
        }
    }

    /// Behind a lock screen the windows look as usual, but the lock screen
    /// takes the input. This asks another program, so it is not for the time
    /// when the X server serves no one else.
    fn refuse_locked_screen(&self) -> Result<(), ToolError> {
        if (self.session.is_screen_locked)() {
            return Err("The screen is locked. Nothing can be seen or operated until the user unlocks it; ask them to, and do not retry before".into());
        }
        Ok(())
    }

    /// Waits until the user has let go of the mouse and the keyboard.
    fn wait_for_user(&self) -> Result<(), ToolError> {
        let interrupts = &self.session.interrupts;
        let deadline = Instant::now() + USER_PATIENCE;
        loop {
            let left = interrupts.touch().last.map_or(Duration::ZERO, |last| {
                USER_RESTS.saturating_sub(last.elapsed())
            });
            self.since.set(Instant::now());
            if let Some(reason) = self.stop_reason() {
                return Err(format!("Stopped: {reason}").into());
            }
            if left.is_zero() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("The user is using the mouse or keyboard. Nothing was done; ask them to let you know when you may go on.".into());
            }
            interrupts.pause(left);
        }
    }

    /// Brings `window` to the front and waits for it to have the focus.
    fn bring_forward(&self, desktop: &Desktop, window: &AppWindow) -> Result<bool, ToolError> {
        desktop.activate(window, self).map_err(message)?;
        for _ in 0..20 {
            if desktop.focused_app().map_err(message)?.as_ref() == Some(&window.app) {
                return Ok(true);
            }
            self.session.interrupts.pause(TICK);
            if let Some(reason) = self.stop_reason() {
                return Err(format!("Stopped: {reason}").into());
            }
        }
        Ok(false)
    }

    /// Asks before a paste of what an application that is not allowed
    /// copied: it would show the model that application's data.
    fn require_paste(
        &self,
        state: &State,
        selection: Selection,
        on_progress: &mut dyn FnMut(AgentProgress),
    ) -> Result<bool, ToolError> {
        let desktop = &state.desktop;
        let source = match desktop.selection_owner(selection).map_err(message)? {
            SelectionOwner::Nobody => return Ok(false),
            SelectionOwner::App(app) => {
                // The window that offers a selection often has no class, so
                // the application is known by its other windows.
                let allowed =
                    self.is_allowed(&app)
                        || desktop.windows().map_err(message)?.iter().any(|window| {
                            window.app.pid == app.pid && self.is_allowed(&window.app)
                        });
                if allowed {
                    return Ok(false);
                }
                format!("`{}`, which is not allowed", app.name())
            }
            SelectionOwner::Unknown => "a program that cannot be named".into(),
        };
        self.ask(
            &format!("The model wants to paste what was copied in {source}."),
            "What is pasted can be read by the model and is sent to its provider.",
            None,
            None,
            self.picture(state, None),
            on_progress,
        )?;
        Ok(true)
    }
}

/// A saved picture and the line of text that stands for it.
type Shown = (String, Option<ImageRef>);

fn message(err: DesktopError) -> ToolError {
    err.to_string().into()
}
