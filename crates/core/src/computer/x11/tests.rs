//! These run against an X server of their own, never the user's display.
//! Windows on separate connections stand for applications, told apart by
//! their `WM_CLASS`.
use super::*;
use crate::computer::Chord;
use std::collections::HashMap;
use std::io::{BufRead as _, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use x11rb::protocol::Event;
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{
    ClipOrdering, ConfigureWindowAux, CreateWindowAux, GrabMode, InputFocus, KeyButMask, ModMask,
    PropMode, Rectangle, StackMode,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::wrapper::ConnectionExt as _;

const PATIENCE: Duration = Duration::from_secs(10);
/// How toolkits address their sign of life at the root window.
const GTK_ANSWERS: EventMask = EventMask::SUBSTRUCTURE_NOTIFY;
const QT_ANSWERS: EventMask = EventMask::STRUCTURE_NOTIFY;

/// An X server without a screen, ended when dropped.
pub(crate) struct Server {
    process: Child,
    pub(crate) display: String,
}

impl Server {
    pub(crate) fn start() -> Self {
        let mut process = Command::new("Xvfb")
            .args(["-displayfd", "1", "-screen", "0", "800x600x24"])
            .args(["-nolisten", "tcp", "-noreset"])
            .env_remove("LD_LIBRARY_PATH")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("Xvfb runs; `nix develop` has it");
        let mut number = String::new();
        BufReader::new(process.stdout.take().unwrap())
            .read_line(&mut number)
            .unwrap();
        let number = number.trim();
        assert!(!number.is_empty(), "Xvfb did not start");
        Self {
            display: format!(":{number}"),
            process,
        }
    }

    fn desktop(&self) -> Desktop {
        Desktop::connect(Some(&self.display)).unwrap()
    }

    fn connect(&self) -> RustConnection {
        x11rb::connect(Some(&self.display)).unwrap().0
    }

    pub(crate) fn app(&self, class: &str, area: Rect, color: u32) -> TestApp {
        TestApp::open(self.connect(), class, area, color)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// An application with one window.
pub(crate) struct TestApp {
    pub(crate) connection: RustConnection,
    pub(crate) window: Window,
}

impl TestApp {
    pub(crate) fn open(connection: RustConnection, class: &str, area: Rect, color: u32) -> Self {
        let root = connection.setup().roots[0].root;
        Self::open_in(connection, root, class, area, color)
    }

    fn open_in(
        connection: RustConnection,
        parent: Window,
        class: &str,
        area: Rect,
        color: u32,
    ) -> Self {
        let window = connection.generate_id().unwrap();
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                parent,
                area.x as i16,
                area.y as i16,
                area.width as u16,
                area.height as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().background_pixel(color).event_mask(
                    EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::KEY_PRESS
                        | EventMask::KEY_RELEASE,
                ),
            )
            .unwrap()
            .check()
            .unwrap();
        connection
            .change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                format!("{}\0{class}\0", class.to_lowercase()).as_bytes(),
            )
            .unwrap()
            .check()
            .unwrap();
        connection.map_window(window).unwrap().check().unwrap();
        Self { connection, window }
    }

    pub(crate) fn focus(&self) {
        self.connection
            .set_input_focus(InputFocus::PARENT, self.window, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
    }

    fn raise(&self) {
        self.connection
            .configure_window(
                self.window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )
            .unwrap()
            .check()
            .unwrap();
    }

    /// The buttons that went down and up here so far.
    pub(crate) fn buttons(&self) -> Vec<(char, u8, u16)> {
        self.events()
            .into_iter()
            .filter_map(|event| match event {
                Event::ButtonPress(event) => Some(('+', event.detail, event.state.into())),
                Event::ButtonRelease(event) => Some(('-', event.detail, event.state.into())),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn events(&self) -> Vec<Event> {
        // The reply comes after every event the server sent before it.
        self.connection.get_input_focus().unwrap().reply().unwrap();
        std::iter::from_fn(|| self.connection.poll_for_event().unwrap()).collect()
    }

    /// Reads keys as a toolkit does, with the layout of the moment each
    /// event is handled, until `end` was typed.
    fn read_text(self, end: char) -> std::thread::JoinHandle<String> {
        self.read_text_after(Duration::ZERO, GTK_ANSWERS, end)
    }

    /// The same for a program that is busy at first. It answers a window
    /// manager's question for a sign of life to those who hear `answers`.
    fn read_text_after(
        self,
        busy: Duration,
        answers: EventMask,
        end: char,
    ) -> std::thread::JoinHandle<String> {
        let atom = |name: &[u8]| {
            let cookie = self.connection.intern_atom(false, name).unwrap();
            cookie.reply().unwrap().atom
        };
        let protocols = atom(b"WM_PROTOCOLS");
        self.connection
            .change_property32(
                PropMode::REPLACE,
                self.window,
                protocols,
                AtomEnum::ATOM,
                &[atom(b"_NET_WM_PING")],
            )
            .unwrap()
            .check()
            .unwrap();
        std::thread::spawn(move || {
            #[expect(clippy::disallowed_methods, reason = "stands for a busy program")]
            std::thread::sleep(busy);
            let layout = || {
                let setup = self.connection.setup();
                let first = setup.min_keycode;
                let mapping = self
                    .connection
                    .get_keyboard_mapping(first, setup.max_keycode - first + 1)
                    .unwrap()
                    .reply()
                    .unwrap();
                let columns = usize::from(mapping.keysyms_per_keycode);
                (first..=setup.max_keycode)
                    .zip(mapping.keysyms.chunks(columns).map(<[u32]>::to_vec))
                    .collect::<HashMap<u8, Vec<u32>>>()
            };
            let mut keys = layout();
            let mut text = String::new();
            let end_of_patience = Instant::now() + PATIENCE;
            loop {
                let Some(event) = self.connection.poll_for_event().unwrap() else {
                    if Instant::now() > end_of_patience {
                        return format!("{text} and no end");
                    }
                    std::thread::yield_now();
                    continue;
                };
                match event {
                    Event::MappingNotify(_) => keys = layout(),
                    Event::ClientMessage(mut question) if question.type_ == protocols => {
                        let root = self.connection.setup().roots[0].root;
                        question.window = root;
                        self.connection
                            .send_event(false, root, answers, question)
                            .unwrap()
                            .check()
                            .unwrap();
                    }
                    Event::KeyPress(key) => {
                        let shift = usize::from(key.state.contains(KeyButMask::SHIFT));
                        let symbol = keys[&key.detail].get(shift).copied().unwrap_or(0);
                        let typed = match symbol {
                            0xff0d => '\n',
                            0xff09 => '\t',
                            0xffe1..=0xffee => continue,
                            symbol => char::from_u32(symbol & 0x00ff_ffff).unwrap(),
                        };
                        if typed == end {
                            return text;
                        }
                        text.push(typed);
                    }
                    _ => {}
                }
            }
        })
    }
}

/// Allows applications by class; everything else is hidden.
struct Allowed(Vec<(&'static str, Access)>);

impl Guard for Allowed {
    fn access(&self, app: &App) -> Access {
        self.0
            .iter()
            .find(|(class, _)| *class == app.class)
            .map_or(Access::Hidden, |(_, access)| *access)
    }
}

fn full(class: &'static str) -> Allowed {
    Allowed(vec![(class, Access::Full)])
}

pub(crate) fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

fn at(x: i32, y: i32) -> Point {
    Point { x, y }
}

fn blocked(result: Result<(), DesktopError>) -> String {
    match result {
        Err(DesktopError::Blocked(why)) => why,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

const SCREEN: Rect = Rect {
    x: 0,
    y: 0,
    width: 800,
    height: 600,
};
const RED: [u8; 3] = [255, 0, 0];
const COVERED: [u8; 3] = [96, 96, 96];
const BACKGROUND: [u8; 3] = [32, 32, 32];

#[test]
fn a_picture_shows_allowed_windows_and_paints_over_the_rest() {
    let server = Server::start();
    let _editor = server.app("Editor", rect(100, 100, 200, 200), 0x00ff_0000);
    let _mail = server.app("Mail", rect(250, 150, 200, 200), 0x0000_00ff);
    let desktop = server.desktop();

    let frame = desktop.capture(SCREEN, &full("Editor")).unwrap();
    let pixel = |x, y| frame.pixels.get_pixel(x, y).0;
    assert_eq!(pixel(120, 120), RED);
    // Where Mail covers it, and where Mail stands alone.
    assert_eq!(pixel(260, 160), COVERED);
    assert_eq!(pixel(400, 300), COVERED);
    assert_eq!(pixel(700, 500), BACKGROUND);
    assert!(!frame.pixels.pixels().any(|pixel| pixel.0 == [0, 0, 255]));
    assert_eq!(frame.hidden.iter().collect::<Vec<_>>(), ["Mail"]);

    let windows = desktop.windows().unwrap();
    let classes: Vec<_> = windows
        .iter()
        .map(|window| window.app.class.as_str())
        .collect();
    assert_eq!(classes, ["Mail", "Editor"]);
    // The server names the process; here every window is this one's.
    assert_eq!(windows[0].app.pid, std::process::id());
    assert_eq!(
        windows[0].app.executable,
        std::env::current_exe().unwrap().canonicalize().unwrap()
    );
    let screens = desktop.screens().unwrap();
    assert_eq!(screens.len(), 1);
    assert_eq!(screens[0].area, SCREEN);

    // A part of the screen in its own pixels, for reading small text.
    let part = desktop
        .capture(rect(90, 90, 40, 40), &full("Editor"))
        .unwrap();
    let (png, view) = part.png(1600).unwrap();
    let decoded = image::load_from_memory(&png).unwrap().into_rgb8();
    assert_eq!(decoded.dimensions(), (40, 40));
    assert_eq!(decoded.get_pixel(5, 5).0, BACKGROUND);
    assert_eq!(decoded.get_pixel(15, 15).0, RED);
    assert_eq!(view.to_desktop(15, 15).unwrap(), at(105, 105));
}

#[test]
fn a_window_that_takes_no_input_does_not_hide_what_a_click_reaches() {
    let server = Server::start();
    let editor = server.app("Editor", rect(0, 0, 400, 400), 0x00ff_0000);
    let shell = server.app("Shell", SCREEN, 0x0000_ff00);
    // As a compositor's window: all over the screen, with input at the top.
    let panel = Rectangle {
        x: 0,
        y: 0,
        width: 800,
        height: 30,
    };
    shell
        .connection
        .shape_rectangles(
            SO::SET,
            SK::INPUT,
            ClipOrdering::UNSORTED,
            shell.window,
            0,
            0,
            &[panel],
        )
        .unwrap()
        .check()
        .unwrap();
    let desktop = server.desktop();

    let frame = desktop.capture(SCREEN, &full("Editor")).unwrap();
    assert_eq!(frame.pixels.get_pixel(50, 10).0, COVERED);
    assert_eq!(frame.pixels.get_pixel(50, 50).0, RED);
    desktop
        .click(at(50, 50), Button::Left, 1, None, &full("Editor"))
        .unwrap();
    assert_eq!(editor.buttons().len(), 2);
    let why = blocked(desktop.click(at(50, 10), Button::Left, 1, None, &full("Editor")));
    assert!(why.contains("`Shell`"), "{why}");
    assert_eq!(shell.buttons(), []);
}

#[test]
fn input_goes_only_as_far_as_the_access_of_its_receiver() {
    let server = Server::start();
    let app = server.app("Term", rect(0, 0, 400, 400), 0);
    app.focus();
    let desktop = server.desktop();
    let point = at(100, 100);
    let ctrl = Chord::parse("ctrl").unwrap();
    type Action<'a> = Box<dyn Fn(&dyn Guard) -> Result<(), DesktopError> + 'a>;
    let gentle: Vec<Action> = vec![
        Box::new(|guard| desktop.click(point, Button::Left, 2, None, guard)),
        Box::new(|guard| desktop.scroll(point, 0, 3, None, guard)),
        Box::new(|guard| desktop.move_to(point, guard)),
    ];
    let strong: Vec<Action> = vec![
        Box::new(|guard| desktop.click(point, Button::Right, 1, None, guard)),
        Box::new(|guard| desktop.click(point, Button::Left, 1, Some(&ctrl), guard)),
        Box::new(|guard| desktop.scroll(point, 0, 1, Some(&ctrl), guard)),
        Box::new(|guard| desktop.drag(&[point, at(200, 200)], None, guard)),
        Box::new(|guard| desktop.type_text("a", guard)),
        Box::new(|guard| desktop.press(&Chord::parse("Return").unwrap(), 1, guard)),
    ];
    for (access, may_click, may_all) in [
        (Access::Hidden, false, false),
        (Access::View, false, false),
        (Access::Click, true, false),
        (Access::Full, true, true),
    ] {
        let guard = Allowed(vec![("Term", access)]);
        for (actions, allowed) in [(&gentle, may_click), (&strong, may_all)] {
            for action in actions {
                app.events();
                let result = action(&guard);
                if allowed {
                    result.unwrap();
                } else {
                    blocked(result);
                    assert!(app.events().is_empty(), "{access:?}");
                }
            }
        }
    }
    // Nothing takes input where there is no window.
    let why = blocked(desktop.click(at(700, 500), Button::Left, 1, None, &full("Term")));
    assert!(why.contains("background"), "{why}");
}

#[test]
fn clicks_and_wheel_steps_arrive_with_their_modifiers() {
    let server = Server::start();
    let app = server.app("Editor", rect(0, 0, 400, 400), 0);
    let desktop = server.desktop();
    let guard = full("Editor");
    let keys = Chord::parse("ctrl+shift").unwrap();
    desktop
        .click(at(10, 10), Button::Right, 1, Some(&keys), &guard)
        .unwrap();
    let [(_, 3, state), (_, 3, _)] = app.buttons()[..] else {
        panic!("one right click")
    };
    assert_eq!(state, u16::from(ModMask::CONTROL | ModMask::SHIFT));
    desktop.scroll(at(10, 10), -1, 2, None, &guard).unwrap();
    let pressed: Vec<u8> = app
        .buttons()
        .iter()
        .filter(|button| button.0 == '+')
        .map(|button| button.1)
        .collect();
    assert_eq!(pressed, [5, 5, 6]);
    assert_eq!(desktop.pointer().unwrap(), at(10, 10));

    let path = [at(20, 20), at(200, 50), at(300, 300)];
    let shift = Chord::parse("shift").unwrap();
    desktop.drag(&path, Some(&shift), &guard).unwrap();
    let [('+', 1, before), ('-', 1, during)] = app.buttons()[..] else {
        panic!("one press and one release")
    };
    assert_eq!(before, u16::from(ModMask::SHIFT));
    assert_eq!(during & u16::from(ModMask::SHIFT), before);
    let after = desktop.connection.query_pointer(desktop.root).unwrap();
    let after = after.reply().unwrap();
    assert_eq!((after.root_x, after.root_y), (300, 300));
    assert_eq!(u16::from(after.mask), 0);
}

/// The race of ADR 28: another window keeps jumping over the target.
#[test]
fn no_click_reaches_a_window_that_slips_over_the_allowed_one() {
    let server = Server::start();
    let editor = server.app("Editor", rect(100, 100, 200, 200), 0);
    let thief = server.app("Thief", rect(100, 100, 200, 200), 0);
    let stop = Arc::new(AtomicBool::new(false));
    let jumping = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut stolen = 0;
            while !stop.load(Ordering::SeqCst) {
                for mode in [StackMode::ABOVE, StackMode::BELOW] {
                    thief
                        .connection
                        .configure_window(thief.window, &ConfigureWindowAux::new().stack_mode(mode))
                        .unwrap();
                    stolen += thief.buttons().len();
                }
            }
            stolen + thief.buttons().len()
        })
    };
    let desktop = server.desktop();
    let guard = full("Editor");
    let (mut sent, mut refused) = (0, 0);
    let deadline = Instant::now() + PATIENCE;
    while (sent < 200 || refused < 20) && Instant::now() < deadline {
        match desktop.click(at(200, 200), Button::Left, 1, None, &guard) {
            Ok(()) => sent += 1,
            Err(DesktopError::Blocked(_)) => refused += 1,
            Err(err) => panic!("{err}"),
        }
    }
    stop.store(true, Ordering::SeqCst);
    assert_eq!(jumping.join().unwrap(), 0);
    assert_eq!(editor.buttons().len(), sent * 2);
    // Otherwise the windows never raced and this shows nothing.
    assert!(sent >= 200 && refused >= 20, "{sent} sent, {refused} not");
}

#[test]
fn any_text_arrives_as_written_and_the_layout_is_put_back() {
    let server = Server::start();
    let app = server.app("Editor", rect(0, 0, 400, 400), 0);
    app.focus();
    let desktop = server.desktop();
    let symbols = |desktop: &Desktop| {
        let setup = desktop.connection.setup();
        let count = setup.max_keycode - setup.min_keycode + 1;
        let mapping = desktop
            .connection
            .get_keyboard_mapping(setup.min_keycode, count)
            .unwrap()
            .reply()
            .unwrap();
        mapping
            .keysyms
            .chunks(usize::from(mapping.keysyms_per_keycode))
            .map(|key| {
                let end = key.iter().rposition(|symbol| *symbol != 0);
                key[..end.map_or(0, |end| end + 1)].to_vec()
            })
            .collect::<Vec<_>>()
    };
    let before = symbols(&desktop);
    // More different characters than the layout has free keys.
    let kana: String = ('ぁ'..='ん').collect();
    let text = format!("Hello, @#~ 日本語 é 🙂\n\tEnd {kana}");
    let reader = app.read_text('\u{2603}');
    desktop
        .type_text(&format!("{text}\u{2603}"), &full("Editor"))
        .unwrap();
    assert_eq!(reader.join().unwrap(), text);
    assert_eq!(symbols(&desktop), before);
    assert!(matches!(
        desktop.type_text("a\u{1b}b", &full("Editor")),
        Err(DesktopError::Invalid(_))
    ));
}

#[test]
fn text_reaches_a_program_that_is_busy_while_it_is_typed() {
    let server = Server::start();
    let app = server.app("Editor", rect(0, 0, 100, 100), 0);
    app.focus();
    let desktop = server.desktop();
    // More different characters than the layout has free keys.
    let text: String = ('ぁ'..='ん').collect();
    let reader = app.read_text_after(Duration::from_millis(400), GTK_ANSWERS, '\u{2603}');
    desktop
        .type_text(&format!("{text}\u{2603}"), &full("Editor"))
        .unwrap();
    assert_eq!(reader.join().unwrap(), text);
}

#[test]
fn typing_goes_on_as_soon_as_the_program_has_answered() {
    for answers in [GTK_ANSWERS, QT_ANSWERS] {
        let server = Server::start();
        let app = server.app("Editor", rect(0, 0, 100, 100), 0);
        app.focus();
        let desktop = server.desktop();
        let reader = app.read_text_after(Duration::ZERO, answers, '\u{2603}');
        let start = Instant::now();
        desktop.type_text("é", &full("Editor")).unwrap();
        // An answer that is not heard takes a second.
        assert!(start.elapsed() < Duration::from_secs(1), "{answers:?}");
        desktop.type_text("\u{2603}", &full("Editor")).unwrap();
        assert_eq!(reader.join().unwrap(), "é");
    }
}

#[test]
fn letters_are_typed_past_an_input_method_that_would_compose_them() {
    let server = Server::start();
    let app = server.app("Editor", rect(0, 0, 100, 100), 0);
    app.focus();
    let desktop = server.desktop();
    // As fcitx and IBus announce themselves.
    let atom = |name: &[u8]| {
        let cookie = app.connection.intern_atom(false, name).unwrap();
        cookie.reply().unwrap().atom
    };
    app.connection
        .change_property32(
            PropMode::REPLACE,
            desktop.root,
            atom(b"XIM_SERVERS"),
            x11rb::protocol::xproto::AtomEnum::ATOM,
            &[atom(b"@server=fcitx")],
        )
        .unwrap()
        .check()
        .unwrap();
    let plain = desktop.layout().unwrap().key(u32::from('a')).unwrap().0;

    let pressed = || -> Vec<u8> {
        app.events()
            .iter()
            .filter_map(|event| match event {
                Event::KeyPress(key) => Some(key.detail),
                _ => None,
            })
            .collect()
    };
    desktop.type_text("a", &full("Editor")).unwrap();
    let typed = pressed();
    assert_eq!(typed.len(), 1);
    assert_ne!(typed[0], plain, "an input method composes the plain key");
    // A key by name is what the user would press.
    desktop
        .press(&Chord::parse("a").unwrap(), 1, &full("Editor"))
        .unwrap();
    assert_eq!(pressed(), [plain]);

    let text = "Sato 京都 é\n\tsecond floor";
    let reader = app.read_text('\u{2603}');
    desktop
        .type_text(&format!("{text}\u{2603}"), &full("Editor"))
        .unwrap();
    assert_eq!(reader.join().unwrap(), text);
}

#[test]
fn typing_ends_when_the_focus_moves_to_a_window_that_is_not_allowed() {
    /// Moves the focus after a few characters, as a dialog that pops up.
    struct Popup<'a> {
        asked: AtomicUsize,
        mail: &'a TestApp,
        desktop: &'a Desktop,
    }
    impl Guard for Popup<'_> {
        fn access(&self, app: &App) -> Access {
            if self.asked.fetch_add(1, Ordering::SeqCst) == 3 {
                // From the connection that holds the server.
                self.desktop
                    .connection
                    .set_input_focus(InputFocus::PARENT, self.mail.window, x11rb::CURRENT_TIME)
                    .unwrap()
                    .check()
                    .unwrap();
                return Access::Hidden;
            }
            full("Editor").access(app)
        }
    }
    let server = Server::start();
    let editor = server.app("Editor", rect(0, 0, 100, 100), 0);
    let mail = server.app("Mail", rect(200, 0, 100, 100), 0);
    editor.focus();
    let desktop = server.desktop();
    let guard = Popup {
        asked: AtomicUsize::new(0),
        mail: &mail,
        desktop: &desktop,
    };
    blocked(desktop.type_text("secret", &guard));
    let presses = |app: &TestApp| {
        app.events()
            .iter()
            .filter(|event| matches!(event, Event::KeyPress(_)))
            .count()
    };
    assert_eq!((presses(&editor), presses(&mail)), (3, 0));
    let why = blocked(desktop.type_text("more", &full("Editor")));
    assert!(why.contains("`Mail`"), "{why}");
    assert_eq!(presses(&mail), 0);
}

#[test]
fn a_stop_releases_what_is_down_and_drops_nothing() {
    struct StopAfter(AtomicUsize);
    impl Guard for StopAfter {
        fn access(&self, _: &App) -> Access {
            Access::Full
        }
        fn stop_reason(&self) -> Option<String> {
            (self.0.fetch_sub(1, Ordering::SeqCst) == 0).then(|| "Escape".into())
        }
    }
    let server = Server::start();
    let app = server.app("Editor", rect(0, 0, 400, 400), 0);
    app.focus();
    let desktop = server.desktop();
    let state = || {
        let pointer = desktop.connection.query_pointer(desktop.root);
        u16::from(pointer.unwrap().reply().unwrap().mask)
    };

    let ctrl = Chord::parse("ctrl").unwrap();
    let result = desktop.drag(
        &[at(20, 20), at(300, 300)],
        Some(&ctrl),
        &StopAfter(AtomicUsize::new(4)),
    );
    assert!(matches!(result, Err(DesktopError::Stopped(why)) if why == "Escape"));
    // The button went up where it went down.
    assert_eq!(desktop.pointer().unwrap(), at(20, 20));
    assert_eq!(app.buttons().len(), 2);
    assert_eq!(state(), 0);

    let shift = Chord::parse("shift+a").unwrap();
    let result = desktop.hold(
        &shift,
        Duration::from_secs(60),
        &StopAfter(AtomicUsize::new(2)),
    );
    assert!(matches!(result, Err(DesktopError::Stopped(_))));
    assert_eq!(state(), 0);

    desktop
        .press_button(at(20, 20), Button::Left, &full("Editor"))
        .unwrap();
    assert_ne!(state(), 0);
    drop(desktop);
    let checker = server.desktop();
    let pointer = checker.connection.query_pointer(checker.root).unwrap();
    assert_eq!(u16::from(pointer.reply().unwrap().mask), 0);
}

#[test]
fn shortcuts_that_another_program_takes_are_refused() {
    let server = Server::start();
    let app = server.app("Editor", rect(0, 0, 400, 400), 0);
    app.focus();
    let desktop = server.desktop();
    let guard = full("Editor");
    let press = |keys: &str| desktop.press(&Chord::parse(keys).unwrap(), 1, &guard);
    press("alt+Tab").unwrap();
    press("ctrl+alt+t").unwrap();

    let shell = server.connect();
    let layout = desktop.layout().unwrap();
    let code = |symbol| layout.key(symbol).unwrap().0;
    shell
        .grab_key(
            false,
            desktop.root,
            ModMask::M1,
            code(0xff09),
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .unwrap()
        .check()
        .unwrap();
    // GNOME takes its keys through XInput 2.
    shell
        .xinput_xi_query_version(2, 2)
        .unwrap()
        .reply()
        .unwrap();
    let refused = shell
        .xinput_xi_passive_grab_device(
            x11rb::CURRENT_TIME,
            desktop.root,
            x11rb::NONE,
            u32::from(code(0x74)),
            xinput::Device::ALL_MASTER,
            xinput::GrabType::KEYCODE,
            xinput::GrabMode22::ASYNC,
            GrabMode::ASYNC,
            xinput::GrabOwner::NO_OWNER,
            &[u32::from(xinput::XIEventMask::KEY_PRESS)],
            &[u32::from(u16::from(ModMask::CONTROL | ModMask::M1))],
        )
        .unwrap()
        .reply()
        .unwrap();
    assert!(refused.modifiers.is_empty());
    app.events();
    for keys in ["alt+Tab", "ctrl+alt+t"] {
        let why = blocked(press(keys));
        assert!(why.contains("shortcut"), "{why}");
    }
    assert!(app.events().is_empty());
    press("ctrl+t").unwrap();
    assert!(!app.events().is_empty());
}

#[test]
fn an_application_updated_while_it_runs_keeps_its_name() {
    let name = |link: &str| without_deleted_mark(link.into());
    assert_eq!(name("/usr/bin/gedit (deleted)"), name("/usr/bin/gedit"));
    assert_eq!(name("/opt/a (b)/app").to_str(), Some("/opt/a (b)/app"));
}

#[test]
fn a_framed_window_belongs_to_its_application_and_the_frame_maker_is_never_allowed() {
    let server = Server::start();
    let manager = server.app("Shell", rect(0, 0, 1, 1), 0);
    let desktop = server.desktop();
    manager
        .connection
        .change_property32(
            PropMode::REPLACE,
            desktop.root,
            desktop.atoms._NET_SUPPORTING_WM_CHECK,
            AtomEnum::WINDOW,
            &[manager.window],
        )
        .unwrap()
        .check()
        .unwrap();
    let frame = server.app("Shell", rect(100, 100, 200, 200), 0x0000_ff00);
    let editor = TestApp::open_in(
        server.connect(),
        frame.window,
        "Editor",
        rect(0, 20, 200, 180),
        0x00ff_0000,
    );
    let everything = Allowed(vec![("Editor", Access::Full), ("Shell", Access::Full)]);
    let click = |x, y| desktop.click(at(x, y), Button::Left, 1, None, &everything);
    // Until the manager marks the client, the window is the manager's own.
    let why = blocked(click(150, 150));
    assert!(why.contains("desktop itself"), "{why}");
    editor
        .connection
        .change_property32(
            PropMode::REPLACE,
            editor.window,
            desktop.atoms.WM_STATE,
            desktop.atoms.WM_STATE,
            &[1, 0],
        )
        .unwrap()
        .check()
        .unwrap();
    click(150, 150).unwrap();
    assert_eq!(editor.buttons().len(), 2);
    let shown = desktop.capture(SCREEN, &full("Editor")).unwrap();
    assert_eq!(shown.pixels.get_pixel(150, 150).0, RED);
    assert_eq!(shown.pixels.get_pixel(150, 110).0, [0, 255, 0]);

    // The editor is minimized: still mapped, below the manager's guard.
    let guard = manager.connection.generate_id().unwrap();
    manager
        .connection
        .create_window(
            0,
            guard,
            desktop.root,
            0,
            0,
            800,
            600,
            0,
            WindowClass::INPUT_ONLY,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();
    manager
        .connection
        .map_window(guard)
        .unwrap()
        .check()
        .unwrap();
    let shown = desktop.capture(SCREEN, &full("Editor")).unwrap();
    assert_eq!(shown.pixels.get_pixel(150, 150).0, BACKGROUND);
    assert!(desktop.windows().unwrap().is_empty());
    blocked(click(150, 150));
}

#[test]
fn a_key_the_user_holds_stops_input() {
    let server = Server::start();
    let app = server.app("Editor", rect(0, 0, 400, 400), 0);
    app.focus();
    let desktop = server.desktop();
    let control = desktop.layout().unwrap().key(0xffe3).unwrap().0;
    let user = server.connect();
    let key = |kind| {
        user.xtest_fake_input(kind, control, 0, x11rb::NONE, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
    };
    key(2);
    let why = blocked(desktop.type_text("w", &full("Editor")));
    assert!(why.contains("holding"), "{why}");
    key(3);
    desktop.type_text("w", &full("Editor")).unwrap();
}

#[test]
fn the_users_input_is_noticed_and_sociums_own_is_not() {
    let server = Server::start();
    let app = server.app("Editor", rect(0, 0, 400, 400), 0);
    app.focus();
    let (sender, inputs) = mpsc::channel();
    let lost = Arc::new(AtomicBool::new(false));
    let ended = lost.clone();
    let sender = Mutex::new(sender);
    let watch = UserInputWatch::start(
        Some(&server.display),
        move |input| sender.lock().unwrap().send(input).unwrap(),
        move || ended.store(true, Ordering::SeqCst),
    )
    .unwrap();
    let desktop = server.desktop();
    let guard = full("Editor");
    let escape = Chord::parse("Escape").unwrap();
    desktop.press(&escape, 1, &guard).unwrap();
    desktop.type_text("aé", &guard).unwrap();
    desktop
        .click(at(50, 50), Button::Left, 1, None, &guard)
        .unwrap();

    // The server's own keyboard stands for the user's. Another program has
    // grabbed the keyboard, as an open menu does.
    let user = server.connect();
    user.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
    let keyboard = user
        .xinput_xi_query_device(xinput::Device::ALL)
        .unwrap()
        .reply()
        .unwrap()
        .infos
        .into_iter()
        .find(|device| device.name == b"Xvfb keyboard")
        .unwrap()
        .deviceid;
    app.connection
        .grab_keyboard(
            false,
            app.window,
            x11rb::CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .unwrap()
        .reply()
        .unwrap();
    let first_event = user
        .query_extension(xinput::X11_EXTENSION_NAME.as_bytes())
        .unwrap()
        .reply()
        .unwrap()
        .first_event;
    let layout = desktop.layout().unwrap();
    for symbol in [0x61, 0xff1b] {
        let code = layout.key(symbol).unwrap().0;
        for kind in [first_event + 1, first_event + 2] {
            user.xtest_fake_input(kind, code, 0, x11rb::NONE, 0, 0, keyboard as u8)
                .unwrap()
                .check()
                .unwrap();
        }
    }
    // The first report is the user's, so none came from Socium.
    assert_eq!(inputs.recv_timeout(PATIENCE), Ok(UserInput::Other));
    assert_eq!(inputs.recv_timeout(PATIENCE), Ok(UserInput::Escape));
    assert!(!lost.load(Ordering::SeqCst));
    drop(watch);
    assert!(lost.load(Ordering::SeqCst));
}

#[test]
fn asking_to_activate_a_window_needs_permission_too() {
    let server = Server::start();
    let app = server.app("Editor", rect(0, 0, 100, 100), 0);
    app.raise();
    let desktop = server.desktop();
    let window = desktop.windows().unwrap().remove(0);
    let watcher = server.connect();
    watcher
        .change_window_attributes(
            desktop.root,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                .event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
        )
        .unwrap()
        .check()
        .unwrap();
    blocked(desktop.activate(&window, &full("Other")));
    // Coming to the front is no input.
    desktop
        .activate(&window, &Allowed(vec![("Editor", Access::View)]))
        .unwrap();
    watcher.get_input_focus().unwrap().reply().unwrap();
    let asked: Vec<_> = std::iter::from_fn(|| watcher.poll_for_event().unwrap())
        .filter_map(|event| match event {
            Event::ClientMessage(message) => Some((message.window, message.type_)),
            _ => None,
        })
        .collect();
    assert_eq!(asked, [(app.window, desktop.atoms._NET_ACTIVE_WINDOW)]);
}
