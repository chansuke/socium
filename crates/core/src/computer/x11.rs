//! The desktop of an X11 session, through the X protocol alone.
use super::{Access, App, DesktopError, Guard, Point, Rect};
use std::path::PathBuf;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::{ConnectError, ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::res::{ClientIdMask, ClientIdSpec, ConnectionExt as _};
use x11rb::protocol::xinput::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, MapState, Window, WindowClass,
};
use x11rb::protocol::{composite, randr, res, shape, xinput, xtest};
use x11rb::rust_connection::RustConnection;

mod capture;
mod input;
#[cfg(test)]
pub(crate) mod tests;
mod watch;

pub use capture::Frame;
pub use input::Button;
pub use watch::{UserInput, UserInputWatch};

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        CLIPBOARD,
        WM_PROTOCOLS,
        WM_STATE,
        XIM_SERVERS,
        _NET_ACTIVE_WINDOW,
        _NET_SUPPORTING_WM_CHECK,
        _NET_WM_PING,
    }
}

macro_rules! display_errors {
    ($($error:ty),*) => {
        $(impl From<$error> for DesktopError {
            fn from(err: $error) -> Self {
                Self::Display(err.to_string())
            }
        })*
    };
}
display_errors!(ConnectError, ConnectionError, ReplyError, ReplyOrIdError);

/// One monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    pub name: String,
    pub primary: bool,
    pub area: Rect,
}

/// A window of an application, as the user sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppWindow {
    pub id: Window,
    pub app: App,
    pub area: Rect,
}

/// A connection that captures the screen and sends input.
pub struct Desktop {
    connection: RustConnection,
    root: Window,
    atoms: Atoms,
    held: input::Held,
}

/// Who owns a window directly below the root.
enum Owner {
    App(App),
    /// The window manager or compositor itself, such as GNOME Shell with its
    /// panel and dialogs. No permission covers it.
    WindowManager,
    /// The server names no local process, as for a program on another host.
    Unknown,
}

impl Owner {
    fn app(self) -> Option<App> {
        match self {
            Self::App(app) => Some(app),
            Self::WindowManager | Self::Unknown => None,
        }
    }
}

/// What a paste takes its text from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    /// What was copied, as Ctrl+V inserts.
    Clipboard,
    /// What was last selected, as the middle button inserts.
    Primary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionOwner {
    Nobody,
    App(App),
    /// Such as the desktop, which keeps what an application that has ended
    /// copied.
    Unknown,
}

/// A window directly below the root.
struct TopLevel {
    id: Window,
    /// Where its top left corner is, inside its border.
    origin: Point,
    /// All of it, with its border.
    outer: Rect,
    owner: Owner,
}

impl Desktop {
    /// Connects to `display`, such as `:0`; `None` takes `DISPLAY`.
    pub fn connect(display: Option<&str>) -> Result<Self, DesktopError> {
        let (connection, screen) = x11rb::connect(display)?;
        for (extension, name) in [
            (composite::X11_EXTENSION_NAME, "Composite"),
            (randr::X11_EXTENSION_NAME, "RANDR"),
            (res::X11_EXTENSION_NAME, "X-Resource"),
            (shape::X11_EXTENSION_NAME, "SHAPE"),
            (xinput::X11_EXTENSION_NAME, "XInput"),
            (xtest::X11_EXTENSION_NAME, "XTEST"),
        ] {
            if connection.extension_information(extension)?.is_none() {
                return Err(DesktopError::Display(format!(
                    "the X server has no {name} extension"
                )));
            }
        }
        let root = connection.setup().roots[screen].root;
        connection.composite_query_version(0, 4)?.reply()?;
        connection.randr_query_version(1, 5)?.reply()?;
        connection.res_query_version(1, 2)?.reply()?;
        connection.xinput_xi_query_version(2, 2)?.reply()?;
        // Keeps what a covered window shows, also without a compositor.
        connection
            .composite_redirect_subwindows(root, Redirect::AUTOMATIC)?
            .check()?;
        let atoms = Atoms::new(&connection)?.reply()?;
        Ok(Self {
            connection,
            root,
            atoms,
            held: input::Held::default(),
        })
    }

    /// The monitors, the primary one first, then from left to right.
    pub fn screens(&self) -> Result<Vec<Screen>, DesktopError> {
        let monitors = self
            .connection
            .randr_get_monitors(self.root, true)?
            .reply()?
            .monitors;
        let mut screens = Vec::new();
        for monitor in monitors {
            let name = self.connection.get_atom_name(monitor.name)?.reply()?.name;
            screens.push(Screen {
                name: String::from_utf8_lossy(&name).into_owned(),
                primary: monitor.primary,
                area: Rect {
                    x: monitor.x.into(),
                    y: monitor.y.into(),
                    width: monitor.width.into(),
                    height: monitor.height.into(),
                },
            });
        }
        screens.sort_by_key(|screen| (!screen.primary, screen.area.x, screen.area.y));
        Ok(screens)
    }

    /// The windows of applications, the topmost first. Menus and tooltips
    /// count as windows of their application.
    pub fn windows(&self) -> Result<Vec<AppWindow>, DesktopError> {
        let mut windows: Vec<AppWindow> = self
            .exclusively(|| self.top_levels())?
            .into_iter()
            .filter_map(|window| match window.owner {
                Owner::App(app) => Some(AppWindow {
                    id: window.id,
                    app,
                    area: window.outer,
                }),
                Owner::WindowManager | Owner::Unknown => None,
            })
            .collect();
        windows.reverse();
        Ok(windows)
    }

    /// The application a click at `point` reaches, if one can be named.
    pub fn app_at(&self, point: Point) -> Result<Option<App>, DesktopError> {
        self.exclusively(|| {
            Ok(self
                .top_level_at(point)?
                .and_then(|id| self.owner(id).app()))
        })
    }

    /// The application that keys go to, if one can be named.
    pub fn focused_app(&self) -> Result<Option<App>, DesktopError> {
        self.exclusively(|| {
            Ok(self
                .focused_top_level()?
                .and_then(|id| self.owner(id).app()))
        })
    }

    /// Who provides what a paste inserts.
    pub fn selection_owner(&self, selection: Selection) -> Result<SelectionOwner, DesktopError> {
        let atom = match selection {
            Selection::Clipboard => self.atoms.CLIPBOARD,
            Selection::Primary => AtomEnum::PRIMARY.into(),
        };
        self.exclusively(|| {
            let window = self.connection.get_selection_owner(atom)?.reply()?.owner;
            if window == x11rb::NONE {
                return Ok(SelectionOwner::Nobody);
            }
            Ok(self
                .owner(window)
                .app()
                .map_or(SelectionOwner::Unknown, SelectionOwner::App))
        })
    }

    /// Where the pointer is.
    pub fn pointer(&self) -> Result<Point, DesktopError> {
        let pointer = self.connection.query_pointer(self.root)?.reply()?;
        Ok(Point {
            x: pointer.root_x.into(),
            y: pointer.root_y.into(),
        })
    }

    /// Asks the window manager to bring `window` to the front and focus it.
    /// It may take a moment, or refuse.
    pub fn activate(&self, window: &AppWindow, guard: &dyn Guard) -> Result<(), DesktopError> {
        self.exclusively(|| {
            proceed(guard)?;
            let owner = self.owner(window.id);
            // It gets no input from this, and is seen only in front.
            check(&owner, guard, Access::View)?;
            let client = self.client_window(window.id).unwrap_or(window.id);
            // Source 2 is a pager: a direct wish of the user.
            let message = ClientMessageEvent::new(
                32,
                client,
                self.atoms._NET_ACTIVE_WINDOW,
                [2, x11rb::CURRENT_TIME, 0, 0, 0],
            );
            self.connection
                .send_event(
                    false,
                    self.root,
                    EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                    message,
                )?
                .check()?;
            Ok(())
        })
    }

    /// Runs `body` while the server serves no other program, so what it
    /// finds still holds when its input arrives. The server also lets go
    /// when this connection closes.
    fn exclusively<T>(
        &self,
        body: impl FnOnce() -> Result<T, DesktopError>,
    ) -> Result<T, DesktopError> {
        self.connection.grab_server()?.check()?;
        let result = body();
        self.connection.ungrab_server()?.check()?;
        result
    }

    /// The visible windows directly below the root, the lowest first.
    fn top_levels(&self) -> Result<Vec<TopLevel>, DesktopError> {
        let root = self.connection.get_geometry(self.root)?.reply()?;
        let mut windows = Vec::new();
        for id in self.connection.query_tree(self.root)?.reply()?.children {
            let (Ok(attributes), Ok(geometry)) = (
                self.connection.get_window_attributes(id)?.reply(),
                self.connection.get_geometry(id)?.reply(),
            ) else {
                continue;
            };
            if attributes.map_state != MapState::VIEWABLE {
                continue;
            }
            let owner = self.owner(id);
            if attributes.class == WindowClass::INPUT_ONLY {
                // Mutter keeps minimized windows mapped, below a window of
                // its own that covers the root and shows nothing.
                let covers_root = geometry.width >= root.width && geometry.height >= root.height;
                if covers_root && matches!(owner, Owner::WindowManager) {
                    windows.clear();
                }
                continue;
            }
            let border = i32::from(geometry.border_width);
            let outer = Rect {
                x: geometry.x.into(),
                y: geometry.y.into(),
                width: u32::from(geometry.width) + 2 * u32::from(geometry.border_width),
                height: u32::from(geometry.height) + 2 * u32::from(geometry.border_width),
            };
            windows.push(TopLevel {
                id,
                origin: Point {
                    x: outer.x + border,
                    y: outer.y + border,
                },
                outer,
                owner,
            });
        }
        Ok(windows)
    }

    /// The window directly below the root that a click at `point` reaches.
    fn top_level_at(&self, point: Point) -> Result<Option<Window>, DesktopError> {
        let (x, y) = coordinates(point)?;
        let child = self
            .connection
            .translate_coordinates(self.root, self.root, x, y)?
            .reply()?
            .child;
        Ok((child != x11rb::NONE).then_some(child))
    }

    /// The window directly below the root that holds the keyboard focus.
    fn focused_top_level(&self) -> Result<Option<Window>, DesktopError> {
        let mut window = self.connection.get_input_focus()?.reply()?.focus;
        // 0 is no focus, and 1 whatever the pointer is over.
        if window <= 1 || window == self.root {
            return Ok(None);
        }
        loop {
            let parent = self.connection.query_tree(window)?.reply()?.parent;
            if parent == self.root {
                return Ok(Some(window));
            }
            if parent == x11rb::NONE {
                return Ok(None);
            }
            window = parent;
        }
    }

    fn owner(&self, window: Window) -> Owner {
        let Some(pid) = self.process_of(window) else {
            return Owner::Unknown;
        };
        // A window manager puts the application's window inside its own.
        if self.is_window_manager(pid) {
            let Some(client) = self.client_window(window) else {
                return Owner::WindowManager;
            };
            return match self.process_of(client) {
                Some(pid) => self.app(pid, client),
                None => Owner::Unknown,
            };
        }
        self.app(pid, window)
    }

    fn app(&self, pid: u32, window: Window) -> Owner {
        // Unreadable for a process of another user.
        let Some(executable) = executable(pid) else {
            return Owner::Unknown;
        };
        let class = self
            .connection
            .get_property(
                false,
                window,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                0,
                1_024,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| {
                // `instance\0class\0`
                let class = reply.value.split(|byte| *byte == 0).nth(1);
                String::from_utf8_lossy(class.unwrap_or_default()).into_owned()
            })
            .unwrap_or_default();
        Owner::App(App {
            pid,
            executable,
            class,
        })
    }

    /// The process the server knows to have created `window`.
    fn process_of(&self, window: Window) -> Option<u32> {
        let spec = ClientIdSpec {
            client: window,
            mask: ClientIdMask::LOCAL_CLIENT_PID,
        };
        let ids = self
            .connection
            .res_query_client_ids(&[spec])
            .ok()?
            .reply()
            .ok()?
            .ids;
        ids.iter()
            .find_map(|id| id.value.first().copied())
            .filter(|pid| *pid > 0)
    }

    fn is_window_manager(&self, pid: u32) -> bool {
        let manager = self
            .connection
            .get_property(
                false,
                self.root,
                self.atoms._NET_SUPPORTING_WM_CHECK,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| reply.value32()?.next())
            .and_then(|window| self.process_of(window));
        manager.is_some_and(|manager| manager == pid || draws_frames_for(manager, pid))
    }

    /// The application's own window inside a frame: the one that the window
    /// manager gave a `WM_STATE`.
    fn client_window(&self, frame: Window) -> Option<Window> {
        let mut level = vec![frame];
        for _ in 0..4 {
            let mut below = Vec::new();
            for window in level {
                let state = self
                    .connection
                    .get_property(false, window, self.atoms.WM_STATE, AtomEnum::ANY, 0, 0)
                    .ok()?
                    .reply();
                if state.is_ok_and(|state| state.type_ != x11rb::NONE) {
                    return Some(window);
                }
                if let Ok(tree) = self.connection.query_tree(window).ok()?.reply() {
                    below.extend(tree.children);
                }
            }
            level = below;
        }
        None
    }
}

/// Whether input that needs `needed` may go to `owner`.
fn check(owner: &Owner, guard: &dyn Guard, needed: Access) -> Result<(), DesktopError> {
    let app = match owner {
        Owner::App(app) => app,
        Owner::WindowManager => {
            return Err(DesktopError::Blocked(
                "That belongs to the desktop itself, such as its panel or a system dialog, which takes no input".into(),
            ));
        }
        Owner::Unknown => {
            return Err(DesktopError::Blocked(
                "That window's program cannot be identified, so it takes no input".into(),
            ));
        }
    };
    let access = guard.access(app);
    if access >= needed {
        return Ok(());
    }
    let name = app.name();
    Err(DesktopError::Blocked(match access {
        Access::Hidden => format!("`{name}` is there, which the user has not allowed"),
        Access::View => format!("`{name}` may only be looked at"),
        Access::Click | Access::Full => {
            format!("`{name}` takes only left clicks and scrolling, without other keys or buttons")
        }
    }))
}

fn proceed(guard: &dyn Guard) -> Result<(), DesktopError> {
    guard
        .stop_reason()
        .map_or(Ok(()), |reason| Err(DesktopError::Stopped(reason)))
}

fn coordinates(point: Point) -> Result<(i16, i16), DesktopError> {
    i16::try_from(point.x)
        .ok()
        .zip(i16::try_from(point.y).ok())
        .ok_or_else(|| {
            DesktopError::Invalid(format!("({}, {}) is not on the desktop", point.x, point.y))
        })
}

fn executable(pid: u32) -> Option<PathBuf> {
    let link = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    Some(without_deleted_mark(link))
}

/// Linux marks the path of a program that was replaced while it ran, as an
/// update does. It is still the same application.
fn without_deleted_mark(link: PathBuf) -> PathBuf {
    match link
        .to_str()
        .and_then(|link| link.strip_suffix(" (deleted)"))
    {
        Some(path) => PathBuf::from(path),
        None => link,
    }
}

/// GNOME draws title bars in a helper that its shell starts. Applications
/// started from the shell can have the same parent, so the helper must also
/// be the system's program of that name.
fn draws_frames_for(manager: u32, pid: u32) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Some(program) = executable(pid) else {
        return false;
    };
    program
        .file_name()
        .is_some_and(|name| name == "mutter-x11-frames")
        && std::fs::metadata(&program).is_ok_and(|file| file.uid() == 0)
        && parent_process(pid) == Some(manager)
}

/// The process that started `pid`, or took it over.
pub(crate) fn parent_process(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name in parentheses may itself hold spaces and parentheses.
    let (_, fields) = stat.rsplit_once(')')?;
    fields.split_whitespace().nth(1)?.parse().ok()
}
