//! Desktop control end to end, against an X server of its own. The windows
//! of this process stand for applications, told apart by their class.
use super::*;
use crate::computer::x11::tests::{Server, TestApp, rect};
use crate::control::ApprovalAnswer::{self, AllowForSession, AllowOnce, Deny};
use std::process::{Command, Stdio};
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt as _};

struct Session {
    server: Server,
    dir: tempfile::TempDir,
    desktop: DesktopControl,
    control: TaskControl,
}

impl Session {
    fn start(rules: ComputerSettings) -> Self {
        let server = Server::start();
        let dir = crate::test_support::make_temp_dir("desktop");
        for sub in ["work", "home", "run", "data/applications"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        let control = TaskControl::default();
        control.enable_interactive_approval();
        let desktop = Self::open(&server, dir.path(), &rules, &control).unwrap();
        Self {
            server,
            dir,
            desktop,
            control,
        }
    }

    fn open(
        server: &Server,
        dir: &Path,
        rules: &ComputerSettings,
        control: &TaskControl,
    ) -> Result<DesktopControl, String> {
        let in_dir = |name: &str| Some(dir.join(name).to_str().unwrap().to_string());
        let mut desktop = DesktopControl::start(
            rules,
            &dir.join("work"),
            &|name| match name {
                "DISPLAY" => Some(server.display.clone()),
                "HOME" => in_dir("home"),
                "XDG_RUNTIME_DIR" => in_dir("run"),
                "XDG_DATA_DIRS" => in_dir("data"),
                "PATH" => crate::host::process_env("PATH"),
                "ANTHROPIC_API_KEY" => Some("sk-must-not-leak".into()),
                _ => None,
            },
            control,
        )?;
        // The screen of the machine that runs the tests may be locked.
        desktop.is_screen_locked = Box::new(|| false);
        Ok(desktop)
    }

    fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    /// Runs a tool and answers what it asks with `answer`. Returns the
    /// result and the requests.
    fn call(
        &self,
        name: &str,
        input: Value,
        answer: impl Fn() -> ApprovalAnswer,
    ) -> (Result<ToolContent, String>, Vec<String>) {
        let mut asked = Vec::new();
        let images = ImageStore::new(self.dir.path().join("images"));
        let work = self.work();
        let result = self.desktop.run(
            name,
            DesktopCall {
                workspace_root: &work,
                tool_use_id: "call",
                input: &input,
                control: &self.control,
                images: &images,
            },
            &mut |event| {
                if let AgentProgress::ApprovalRequested {
                    request_id, input, ..
                } = event
                {
                    asked.push(input);
                    assert!(self.control.answer(request_id, answer()));
                }
            },
        );
        let result = match result {
            Ok(content) if content.completed().is_some() => Err(content.to_string()),
            result => result.map_err(|err| err.to_string()),
        };
        (result, asked)
    }

    fn act(
        &self,
        actions: Value,
        answer: ApprovalAnswer,
    ) -> (Result<ToolContent, String>, Vec<String>) {
        self.call(COMPUTER_TOOL_NAME, json!({"actions": actions}), || answer)
    }
}

fn click(x: i32, y: i32) -> Value {
    json!({"action": "left_click", "coordinate": [x, y]})
}

/// Not a test: the program that the tests below start. It opens a window,
/// owns the clipboard and stays until it is ended.
#[test]
#[ignore = "started by other tests"]
fn helper_program() {
    if !std::env::args().any(|arg| arg == "--exact") {
        return;
    }
    let (connection, _) = x11rb::connect(None).unwrap();
    let app = TestApp::open(connection, "Built", rect(300, 300, 100, 100), 0x00ff00);
    let clipboard = app
        .connection
        .intern_atom(false, b"CLIPBOARD")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    app.connection
        .set_selection_owner(app.window, clipboard, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    println!("helper is ready");
    while x11rb::connection::Connection::wait_for_event(&app.connection).is_ok() {}
}

fn helper_command() -> [String; 5] {
    [
        std::env::current_exe().unwrap().to_str().unwrap().into(),
        "--ignored".into(),
        "--exact".into(),
        "desktop::tests::helper_program".into(),
        "--nocapture".into(),
    ]
}

#[test]
fn an_application_is_used_only_after_the_user_allowed_it() {
    let session = Session::start(ComputerSettings::default());
    let app = session.server.app("Editor", rect(0, 0, 100, 100), 0xff0000);
    let _other = session.server.app("Mail", rect(200, 0, 100, 100), 0x0000ff);

    // Looking needs no answer; what is not allowed is only named.
    let (seen, asked) = session.act(json!([{"action": "screenshot"}]), Deny);
    let seen = seen.unwrap();
    assert!(asked.is_empty());
    assert_eq!(seen.images().len(), 1);
    assert!(seen.as_str().contains("Editor, Mail"), "{}", seen.as_str());

    let (denied, asked) = session.act(json!([click(50, 50), click(50, 50)]), Deny);
    let denied = denied.unwrap_err();
    assert!(denied.contains("Action 1 of 2"), "{denied}");
    assert!(denied.contains("were not run"), "{denied}");
    assert_eq!(asked.len(), 1);
    assert!(asked[0].contains("`Editor`"), "{}", asked[0]);
    assert!(app.buttons().is_empty());

    // Once is for one call, however many actions it has.
    for _ in 0..2 {
        let (done, asked) = session.act(json!([click(50, 50), click(50, 50)]), AllowOnce);
        assert!(!done.unwrap().as_str().contains("Editor"));
        assert_eq!(asked.len(), 1);
        assert_eq!(app.buttons().len(), 4);
    }
    let (done, asked) = session.act(json!([click(50, 50)]), AllowForSession);
    done.unwrap();
    assert_eq!(asked.len(), 1);
    let (done, asked) = session.act(json!([click(50, 50)]), Deny);
    assert!(asked.is_empty());
    // The other application stays hidden.
    assert!(done.unwrap().as_str().contains("not allowed: Mail"));
    assert_eq!(app.buttons().len(), 4);
}

#[test]
fn a_locked_screen_is_neither_seen_nor_operated() {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let mut session = Session::start(ComputerSettings::default());
    let app = session
        .server
        .app("Editor", rect(0, 0, 100, 100), 0x00ff_0000);
    let locked = Arc::new(AtomicBool::new(true));
    let now = locked.clone();
    session.desktop.is_screen_locked = Box::new(move || now.load(Relaxed));

    let (result, asked) = session.act(json!([click(50, 50)]), AllowForSession);
    let refused = result.unwrap_err();
    assert!(refused.contains("The screen is locked"), "{refused}");
    assert!(asked.is_empty());

    // It gets locked while the question waits.
    locked.store(false, Relaxed);
    let actions = json!({"actions": [click(50, 50)]});
    let (result, asked) = session.call(COMPUTER_TOOL_NAME, actions, || {
        locked.store(true, Relaxed);
        AllowOnce
    });
    let refused = result.unwrap_err();
    assert!(
        refused.contains("failed: The screen is locked"),
        "{refused}"
    );
    assert!(
        refused.contains("No screenshot could be taken"),
        "{refused}"
    );
    assert_eq!(asked.len(), 1);
    assert!(app.buttons().is_empty());

    locked.store(false, Relaxed);
    let (result, _) = session.act(json!([click(50, 50)]), AllowOnce);
    result.unwrap();
    assert_eq!(app.buttons().len(), 2);
}

#[test]
fn a_picture_waits_for_a_program_that_draws_late() {
    let session = Session::start(ComputerSettings::default());
    let app = session
        .server
        .app("Editor", rect(0, 0, 100, 100), 0x00ff_0000);
    let drawing = std::thread::spawn(move || {
        while !matches!(
            app.connection.wait_for_event().unwrap(),
            Event::ButtonPress(_)
        ) {}
        #[expect(
            clippy::disallowed_methods,
            reason = "stands for a program that is slow to draw"
        )]
        std::thread::sleep(std::time::Duration::from_millis(250));
        let blue = ChangeWindowAttributesAux::new().background_pixel(0x0000_00ff);
        app.connection
            .change_window_attributes(app.window, &blue)
            .unwrap();
        app.connection
            .clear_area(false, app.window, 0, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
        app
    });
    let (result, _) = session.act(json!([click(50, 50)]), AllowOnce);
    let _app = drawing.join().unwrap();
    let result = result.unwrap();
    let [seen] = result.images() else {
        panic!("one screenshot")
    };
    let files = crate::images::ImageFiles::new(ImageStore::new(session.dir.path().join("images")));
    let seen = files.read(&seen.file, false).unwrap().bytes;
    let seen = image::load_from_memory(&seen).unwrap().into_rgb8();
    assert_eq!(seen.get_pixel(50, 50).0, [0, 0, 255]);
}

#[test]
fn a_remote_user_sees_what_a_question_is_about_and_the_model_does_not() {
    let session = Session::start(ComputerSettings::default());
    let _editor = session
        .server
        .app("Editor", rect(0, 0, 100, 100), 0x00ff_0000);
    let _other = session
        .server
        .app("Other", rect(200, 0, 100, 100), 0x0000_ff00);
    let store = ImageStore::new(session.dir.path().join("images"));
    let files = crate::images::ImageFiles::new(store.clone());
    let work = session.work();
    let input = json!({"actions": [click(50, 50)]});
    let ask = || {
        let mut shown = Vec::new();
        let result = session.desktop.run(
            COMPUTER_TOOL_NAME,
            DesktopCall {
                workspace_root: &work,
                tool_use_id: "call",
                input: &input,
                control: &session.control,
                images: &store,
            },
            &mut |event| {
                if let AgentProgress::ApprovalRequested {
                    request_id, image, ..
                } = event
                {
                    let picture = image.map(|image| {
                        let bytes = files.read(&image.file, false).unwrap().bytes;
                        let pixels = image::load_from_memory(&bytes).unwrap().into_rgb8();
                        (image, pixels)
                    });
                    shown.push(picture);
                    assert!(session.control.answer(request_id, Deny));
                }
            },
        );
        (result.unwrap(), shown)
    };

    // At the host, the user sees the screen itself.
    assert!(matches!(ask().1[..], [None]));

    session.control.enable_approval_images();
    let (result, shown) = ask();
    let [Some((image, pixels))] = &shown[..] else {
        panic!("one question with a picture")
    };
    assert_eq!(pixels.get_pixel(50, 50).0, [255, 0, 0]);
    // Another application stays hidden from the picture too.
    assert_ne!(pixels.get_pixel(250, 50).0, [0, 255, 0]);
    // It is gone with the answer, and the model's own picture hides both.
    assert!(files.read(&image.file, false).is_err());
    let [seen] = result.images() else {
        panic!("one screenshot")
    };
    let seen = files.read(&seen.file, false).unwrap().bytes;
    let seen = image::load_from_memory(&seen).unwrap().into_rgb8();
    assert_ne!(seen.get_pixel(50, 50).0, [255, 0, 0]);
}

#[test]
fn a_providers_safety_check_is_asked_before_anything_runs() {
    let session = Session::start(ComputerSettings::default());
    let app = session.server.app("Editor", rect(0, 0, 100, 100), 0);
    session
        .act(json!([click(50, 50)]), AllowForSession)
        .0
        .unwrap();
    assert_eq!(app.buttons().len(), 2);
    let input = crate::providers::computer::from_openai(&json!({
        "type": "computer_call",
        "pending_safety_checks": [{"id": "sc_1", "code": "x", "message": "This sends money"}],
        "actions": [{"type": "click", "button": "left", "x": 50, "y": 50}],
    }));
    let (refused, asked) = session.call(COMPUTER_TOOL_NAME, input.clone(), || Deny);
    assert!(refused.unwrap_err().starts_with("Denied"));
    assert_eq!(asked.len(), 1);
    assert!(asked[0].contains("This sends money"), "{}", asked[0]);
    assert!(app.buttons().is_empty());
    let (done, asked) = session.call(COMPUTER_TOOL_NAME, input, || AllowOnce);
    done.unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(app.buttons().len(), 2);
}

#[test]
fn a_click_without_a_place_is_made_where_the_pointer_is() {
    let session = Session::start(ComputerSettings::default());
    let app = session.server.app("Editor", rect(0, 0, 100, 100), 0);
    let actions = json!([
        {"action": "mouse_move", "coordinate": [50, 50]},
        {"action": "left_click"},
        {"action": "left_mouse_down"},
        {"action": "mouse_move", "coordinate": [60, 60]},
        {"action": "left_mouse_up"},
    ]);
    session.act(actions, AllowOnce).0.unwrap();
    assert_eq!(app.buttons().len(), 4);
    let screen = json!({"action": "switch_screen", "screen": 9});
    let (missing, _) = session.call(COMPUTER_APP_TOOL_NAME, screen, || Deny);
    assert!(missing.unwrap_err().contains("There are"));
}

#[test]
fn some_applications_are_limited_or_refused_whatever_the_user_answers() {
    let session = Session::start(ComputerSettings {
        allow_apps: Vec::new(),
        deny_apps: vec!["mail".into()],
    });
    let browser = session.server.app("Firefox", rect(0, 0, 100, 100), 0);
    let denied = session.server.app("Mail", rect(200, 0, 100, 100), 0);
    let terminal = session.server.app("XTerm", rect(400, 0, 100, 100), 0);
    let code = session.server.app("Code", rect(600, 0, 100, 100), 0);
    let refused = |actions: Value| {
        let (result, asked) = session.act(actions, AllowForSession);
        assert!(asked.is_empty(), "{asked:?}");
        result.unwrap_err()
    };

    assert!(refused(json!([click(50, 50)])).contains("cannot click"));
    assert!(refused(json!([click(250, 50)])).contains("deny_apps"));
    // No window here belongs to what started the tests, so any terminal may
    // be the one with the approvals.
    assert!(refused(json!([click(450, 50)])).contains("terminal Socium runs in"));
    code.focus();
    assert!(refused(json!([{"action": "type", "text": "x"}])).contains("cannot type"));
    let right = json!([{"action": "right_click", "coordinate": [650, 50]}]);
    assert!(refused(right).contains("does not take this input"));
    for app in [&browser, &denied, &terminal, &code] {
        assert!(app.buttons().is_empty());
    }
    let (done, asked) = session.act(json!([click(650, 50)]), AllowOnce);
    done.unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(code.buttons().len(), 2);

    // A browser may be seen once allowed.
    let focus = json!({"action": "focus", "name": "firefox"});
    let (front, asked) = session.call(COMPUTER_APP_TOOL_NAME, focus, || AllowForSession);
    assert!(front.unwrap().as_str().contains("cannot click"));
    assert_eq!(asked.len(), 1);
    let (seen, _) = session.act(json!([{"action": "screenshot"}]), Deny);
    assert!(!seen.unwrap().as_str().contains("Firefox"));
}

#[test]
fn the_users_own_input_ends_the_call_and_escape_the_turn() {
    let session = Session::start(ComputerSettings::default());
    let app = session.server.app("Editor", rect(0, 0, 100, 100), 0);
    session
        .act(json!([click(50, 50)]), AllowForSession)
        .0
        .unwrap();
    assert_eq!(app.buttons().len(), 2);

    let wait_then_click = json!([{"action": "wait", "duration": 0.5}, click(50, 50)]);
    let during = |input: UserInput| {
        std::thread::scope(|scope| {
            scope.spawn(|| {
                // While the first action waits.
                while !session.desktop.interrupts.touch().armed {
                    std::thread::yield_now();
                }
                session.desktop.interrupts.pause(Duration::from_millis(200));
                session.desktop.interrupts.report(input);
            });
            session.act(wait_then_click.clone(), Deny).0.unwrap_err()
        })
    };
    session.desktop.end_turn();
    let stopped = during(UserInput::Other);
    assert!(stopped.contains("Action 2 of 2"), "{stopped}");
    assert!(
        stopped.contains("the user moved the mouse or typed"),
        "{stopped}"
    );
    assert!(!session.control.is_cancelled());

    // The next call goes on once the user rests.
    session.act(json!([click(50, 50)]), Deny).0.unwrap();
    assert_eq!(app.buttons().len(), 2);

    session.desktop.end_turn();
    let stopped = during(UserInput::Escape);
    assert!(stopped.contains("cancelled"), "{stopped}");
    assert!(session.control.is_cancelled());
    assert!(app.buttons().is_empty());

    // Outside a turn, Escape is the user's own.
    session.control.reset_cancellation();
    session.desktop.end_turn();
    session.desktop.interrupts.report(UserInput::Escape);
    assert!(!session.control.is_cancelled());
}

#[test]
fn a_paste_of_what_another_application_copied_is_asked_about() {
    let session = Session::start(ComputerSettings::default());
    let app = session.server.app("Editor", rect(0, 0, 100, 100), 0);
    app.focus();
    let [program, arguments @ ..] = helper_command();
    let mut helper = Command::new(program)
        .args(arguments)
        .env("DISPLAY", &session.server.display)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let output = std::io::BufReader::new(helper.stdout.take().unwrap());
    assert!(
        std::io::BufRead::lines(output).any(|line| line.unwrap().contains("ready")),
        "the helper ended"
    );
    let keys = || {
        app.events()
            .into_iter()
            .filter(|event| matches!(event, Event::KeyPress(_)))
            .count()
    };
    let press = |keys: &str| json!([{"action": "key", "text": keys}]);
    session.act(press("a"), AllowForSession).0.unwrap();
    assert_eq!(keys(), 1);

    let (refused, asked) = session.act(press("ctrl+v"), Deny);
    refused.unwrap_err();
    assert_eq!(asked.len(), 1);
    assert!(asked[0].contains("`Built`"), "{}", asked[0]);
    assert_eq!(keys(), 0);

    let (done, asked) = session.act(press("ctrl+v"), AllowOnce);
    done.unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(keys(), 2);
    helper.kill().unwrap();
    helper.wait().unwrap();
}

#[test]
fn a_program_of_the_workspace_runs_as_shown_and_ends_with_desktop_control() {
    let session = Session::start(ComputerSettings::default());
    let script = session.work().join("app.sh");
    let words = helper_command().map(|word| format!("'{word}'")).join(" ");
    let source = format!("echo \"key=$ANTHROPIC_API_KEY.\"\nexec {words}\n");
    std::fs::write(&script, &source).unwrap();
    let run = json!({"action": "run", "command": ["sh", "app.sh", "two words"]});

    let (refused, asked) = session.call(COMPUTER_APP_TOOL_NAME, run.clone(), || {
        std::fs::write(&script, "echo changed").unwrap();
        AllowOnce
    });
    assert!(
        refused
            .unwrap_err()
            .contains("changed while the user was asked")
    );
    assert!(asked[0].contains("\"two words\"") && asked[0].contains("app.sh (SHA-256"));

    std::fs::write(&script, &source).unwrap();
    let (started, asked) = session.call(COMPUTER_APP_TOOL_NAME, run.clone(), || AllowOnce);
    let started = started.unwrap();
    assert_eq!(asked.len(), 1);
    // Keys of Socium's own environment stay out of it.
    assert!(started.as_str().contains("key=."), "{}", started.as_str());
    let pid = session.desktop.lock_state().started[0].pid();
    assert!(parent_process(pid).is_some());

    // Its window needs no further answer, but running it again does.
    let (done, asked) = session.act(json!([click(350, 350)]), Deny);
    done.unwrap();
    assert!(asked.is_empty());
    let (again, asked) = session.call(COMPUTER_APP_TOOL_NAME, run, || Deny);
    again.unwrap_err();
    assert_eq!(asked.len(), 1);

    drop(session);
    assert!(parent_process(pid).is_none());
}

#[test]
fn only_programs_of_the_workspace_are_run() {
    let session = Session::start(ComputerSettings::default());
    std::fs::write(session.work().join("notes.txt"), "x").unwrap();
    for command in [
        json!([]),
        json!(["sh", "-c", "true"]),
        json!(["env", "notes.txt"]),
        json!(["/bin/sh", "notes.txt"]),
        json!(["../home"]),
    ] {
        let run = json!({"action": "run", "command": command});
        let (refused, asked) = session.call(COMPUTER_APP_TOOL_NAME, run, || AllowOnce);
        assert!(refused.is_err(), "{command}");
        assert!(asked.is_empty(), "{command}");
    }
}

#[test]
fn one_session_at_a_time_has_the_desktop() {
    let session = Session::start(ComputerSettings::default());
    let shot = json!([{"action": "screenshot"}]);
    session.act(shot.clone(), Deny).0.unwrap();
    let Session {
        server,
        dir,
        desktop,
        control,
    } = session;
    let second = Session {
        desktop: Session::open(&server, dir.path(), &ComputerSettings::default(), &control)
            .unwrap(),
        server,
        dir,
        control,
    };
    let refused = second.act(shot.clone(), Deny).0.unwrap_err();
    assert!(refused.contains("already in use"), "{refused}");
    drop(desktop);
    second.act(shot, Deny).0.unwrap();
}

#[test]
fn a_wayland_session_is_told_why_it_cannot_be_used() {
    let start = |variables: &[(&str, &str)]| {
        DesktopControl::start(
            &ComputerSettings::default(),
            Path::new("/"),
            &|name| {
                variables
                    .iter()
                    .find(|(own, _)| *own == name)
                    .map(|(_, value)| value.to_string())
            },
            &TaskControl::default(),
        )
        .err()
        .unwrap()
    };
    assert!(start(&[("DISPLAY", ":0"), ("XDG_SESSION_TYPE", "wayland")]).contains("X11"));
    assert!(start(&[]).contains("DISPLAY"));
}
