//! Sites of the web in a real Chrome (ADR 27). They are servers on this
//! machine under public names, which Chrome is told are public addresses.
use super::tests::{Server, browser_with, reference};
use super::*;
use crate::control::ApprovalAnswer;

/// A site by its name in the tests, such as `shop`.
fn origin(name: &str, server: &Server) -> String {
    let port = server.address.rsplit(':').next().unwrap();
    format!("http://{name}.test:{port}")
}

struct Fixture {
    browser: BrowserControl,
    /// The one the user runs, when Socium uses it.
    user: Option<Chrome>,
    dir: tempfile::TempDir,
    control: TaskControl,
    /// How the user answers, first to last; nobody is there without any.
    answers: RefCell<Vec<ApprovalAnswer>>,
    asked: RefCell<Vec<String>>,
}

use ApprovalAnswer::{AllowForSession, AllowOnce, Deny};
use BrowserProfile::{Attached, Isolated};

impl Fixture {
    /// `None` without a Chrome to test with.
    fn open(servers: &[&Server]) -> Option<Self> {
        Self::open_with(BrowserSettings::default(), servers)
    }

    fn open_with(settings: BrowserSettings, servers: &[&Server]) -> Option<Self> {
        Self::open_as(Isolated, settings, servers)
    }

    fn open_as(
        profile: BrowserProfile,
        settings: BrowserSettings,
        servers: &[&Server],
    ) -> Option<Self> {
        let dir = tempfile::tempdir().unwrap();
        let mut browser = browser_with(&settings, &dir.path().join("run"))?;
        let web = browser.web.as_mut().unwrap();
        web.profile = Some(dir.path().join("state/browser-profile"));
        let public: Vec<String> = servers
            .iter()
            .map(|server| format!("{}=public", server.address))
            .collect();
        web.arguments = vec![
            "--host-resolver-rules=MAP *.test 127.0.0.1".into(),
            format!("--ip-address-space-overrides={}", public.join(",")),
        ];
        let user = (profile == Attached).then(|| {
            let data_dir = dir.path().join("config/google-chrome");
            web.data_dirs = vec![data_dir.clone()];
            let arguments = web.arguments.clone();
            users_chrome(browser.program.as_ref().unwrap(), &data_dir, arguments)
        });
        browser.set_web(Some(profile)).unwrap();
        let control = TaskControl::default();
        control.enable_interactive_approval();
        Some(Self {
            user,
            dir,
            browser,
            control,
            answers: RefCell::default(),
            asked: RefCell::default(),
        })
    }

    fn call(&self, answers: &[ApprovalAnswer], actions: Value) -> ToolContent {
        self.answers.replace(answers.to_vec());
        self.asked.borrow_mut().clear();
        let images = ImageStore::new(self.dir.path().join("images"));
        let done = self
            .browser
            .run(
                BROWSER_TOOL_NAME,
                BrowserCall {
                    workspace_root: self.dir.path(),
                    tool_use_id: "call",
                    input: &json!({"actions": actions}),
                    control: &self.control,
                    images: Some(&images),
                    sensitive: &PathPatterns::new(&[".env"]),
                },
                &mut |event| {
                    if let AgentProgress::ApprovalRequested {
                        request_id, input, ..
                    } = event
                    {
                        self.asked.borrow_mut().push(input);
                        let answer = self.answers.borrow_mut().remove(0);
                        assert!(self.control.answer(request_id, answer));
                    }
                },
            )
            .unwrap();
        assert!(
            self.answers.borrow().is_empty(),
            "asked only {:?} for {actions}: {}",
            self.asked.borrow(),
            done.as_str()
        );
        done
    }

    fn act(&self, answers: &[ApprovalAnswer], actions: Value) -> String {
        self.call(answers, actions).as_str().to_string()
    }

    fn asked(&self) -> String {
        self.asked.borrow().join("\n")
    }

    /// What the user does in their Chrome.
    fn as_user(&self, session: Option<&str>, method: &str, params: Value) -> Value {
        let user = self.user.as_ref().unwrap().connection();
        user.call(session, method, params, CALL_PATIENCE, &|| false)
            .unwrap()
    }

    /// Opens a tab as the user and returns its session.
    fn open_as_user(&self, url: &str) -> String {
        let made = self.as_user(None, "Target.createTarget", json!({"url": url}));
        let attach = json!({"targetId": made["targetId"], "flatten": true});
        self.as_user(None, "Target.attachToTarget", attach)["sessionId"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn run_as_user(&self, session: &str, script: &str) -> Value {
        let run = json!({"expression": script, "awaitPromise": true, "userGesture": true});
        self.as_user(Some(session), "Runtime.evaluate", run)["result"]["value"].clone()
    }
}

/// A Chrome that takes connections without asking, as one started for it
/// does. The test speaks to it over its pipe, as the user would by hand.
fn users_chrome(program: &Path, data_dir: &Path, mut arguments: Vec<String>) -> Chrome {
    std::fs::create_dir_all(data_dir).unwrap();
    arguments.extend(
        [
            "--headless=new",
            "--no-first-run",
            "--password-store=basic",
            "--remote-debugging-port=0",
            "about:blank",
        ]
        .map(String::from),
    );
    let env = [("HOME".to_string(), data_dir.display().to_string())];
    let chrome = Chrome::start(program, &arguments, &env, data_dir, |_, _| {}).unwrap();
    // It answers once it is up, and by then has written its port or soon does.
    let version = |patience| {
        chrome
            .connection()
            .call(None, "Browser.getVersion", json!({}), patience, &|| false)
    };
    version(START_PATIENCE).unwrap();
    let until = Instant::now() + START_PATIENCE;
    while !std::fs::read_to_string(data_dir.join("DevToolsActivePort"))
        .is_ok_and(|text| text.contains("/devtools/browser/"))
    {
        assert!(Instant::now() < until, "no port was opened");
        version(START_PATIENCE).unwrap();
    }
    chrome
}

fn page(path: &'static str, body: &str) -> (&'static str, String, String) {
    (path, String::new(), body.into())
}

fn open(url: impl std::fmt::Display) -> Value {
    json!({"action": "navigate", "url": url.to_string()})
}

#[test]
fn no_site_gets_a_request_before_the_user_allows_it() {
    no_request_goes_out_before_leave(Isolated);
}

#[test]
fn no_site_gets_a_request_from_the_users_chrome_before_they_allow_it() {
    no_request_goes_out_before_leave(Attached);
}

fn no_request_goes_out_before_leave(profile: BrowserProfile) {
    let other = Server::start(vec![page("/x", "<title>Other</title>arrived")]);
    let there = format!("{}/x", origin("other", &other));
    let ways = format!(
        r#"<title>Shop</title><a id=link href="{there}?link">Link</a>
<a id=tab target=_blank href="{there}?tab">Tab</a><a id=bare target=_blank rel=noopener href="{there}?bare">Bare</a>
<a id=redirect href=/away>Redirect</a><form id=form method=post action="{there}?form"><input name=q value=secret><button>Send</button></form>
<button onclick="location = '{there}?script'">Script</button><button onclick="window.open('{there}?open')">Open</button>
<a href=/turn>Refresh</a>"#
    );
    let shop = Server::start(vec![
        page("/", &ways),
        (
            "/away",
            format!("Location: {there}?redirect\r\n"),
            String::new(),
        ),
        page(
            "/turn",
            &format!(
                "<title>Turn</title><meta http-equiv=refresh content='0;url={there}?refresh'>"
            ),
        ),
    ]);
    let settings = BrowserSettings::default();
    let Some(fixture) = Fixture::open_as(profile, settings, &[&other, &shop]) else {
        return;
    };
    let home = origin("shop", &shop);
    let refused = fixture.act(&[Deny], json!([open(&home), {"action": "read_page"}]));
    assert!(refused.contains("did not allow"), "{refused}");
    assert_eq!(shop.asked(), 0);
    assert!(fixture.asked().contains(&home), "{}", fixture.asked());

    let read = fixture.act(
        &[AllowForSession],
        json!([open(&home), {"action": "read_page"}]),
    );
    assert!(read.contains("titled \"Shop\""), "{read}");
    let labels = [
        ("\"Link\"", "link"),
        ("\"Tab\"", "tab"),
        ("\"Bare\"", "bare"),
        ("\"Redirect\"", "redirect"),
        ("\"Send\"", "form"),
        ("\"Script\"", "script"),
        ("\"Open\"", "open"),
        ("\"Refresh\"", "refresh"),
    ];
    // Operating is asked about once; from then on only the other site.
    let mut first = vec![AllowForSession];
    for (label, way) in labels {
        let mut answers = std::mem::take(&mut first);
        answers.push(Deny);
        println!("by {way}");
        let page = fixture.act(&[], json!([{"action": "read_page"}]));
        assert!(page.contains("Tab 1 is at"), "{way}: {page}");
        let done = fixture.act(
            &answers,
            json!([
                {"action": "left_click", "tab_id": 1, "target": reference(&page, label)},
                {"action": "wait", "duration": 0.3}
            ]),
        );
        assert!(
            fixture.asked().contains(&format!("{there}?{way}")),
            "{way}: {}",
            fixture.asked()
        );
        assert!(done.contains("did not go to"), "{way}: {done}");
    }
    assert_eq!(other.asked(), 0, "a request got out");

    // The page that turned to the other site by itself is still there.
    let page = fixture.act(&[], json!([open(&home), {"action": "read_page"}]));
    let went = fixture.act(
        &[AllowOnce],
        json!([
            {"action": "left_click", "tab_id": 1, "target": reference(&page, "\"Send\"")},
            {"action": "get_page_text", "tab_id": 1}
        ]),
    );
    assert!(fixture.asked().contains("send a form to"));
    assert!(went.contains("arrived"), "{went}");
    // Once there, the page also gets its icon.
    let asked = other.asked.lock().unwrap().clone();
    let pages: Vec<_> = asked
        .iter()
        .filter(|path| *path != "/favicon.ico")
        .collect();
    assert_eq!(pages, ["/x?form"]);
}

#[test]
fn leave_to_read_a_page_is_asked_again_for_a_click() {
    let shop = Server::start(vec![page(
        "/",
        "<title>Shop</title><button onclick=\"this.textContent = 'bought'\">Buy</button>",
    )]);
    let Some(fixture) = Fixture::open(&[&shop]) else {
        return;
    };
    let read = fixture.act(
        &[AllowOnce],
        json!([open(origin("shop", &shop)), {"action": "read_page"}]),
    );
    // Allowed once, a page stays readable while the tab shows its site.
    let again = fixture.act(&[], json!([{"action": "read_page"}]));
    assert!(again.contains("\"Buy\""), "{again}");
    let click = json!({"action": "left_click", "target": reference(&read, "\"Buy\"")});
    let look = json!({"action": "read_page"});

    let refused = fixture.act(&[Deny], json!([click]));
    assert!(refused.contains("did not allow"), "{refused}");
    let kept = fixture.act(&[], json!([look]));
    assert!(kept.contains("\"Buy\""), "{kept}");
    // One answer covers the rest of its call, and no later one.
    let bought = fixture.act(&[AllowOnce], json!([click, click, look]));
    assert!(bought.contains("\"bought\""), "{bought}");
    fixture.act(&[Deny], json!([click]));
    fixture.act(&[AllowForSession], json!([click]));
    fixture.act(&[], json!([click]));
}

#[test]
fn a_site_gets_a_file_only_after_the_user_saw_it_each_time() {
    let shop = Server::start(vec![page(
        "/",
        "<title>Shop</title><label>Photo <input type=file id=f></label><p id=out>none</p>
<script>f.onchange = show; async function show() { out.textContent = 'got ' + await f.files[0].text() }</script>
<button onclick=show()>Again</button>",
    )]);
    let Some(mut fixture) = Fixture::open(&[&shop]) else {
        return;
    };
    let note = fixture.dir.path().join("note.txt");
    std::fs::write(&note, "meet at noon").unwrap();
    let home = origin("shop", &shop);
    let read = fixture.act(
        &[AllowForSession],
        json!([open(&home), {"action": "read_page"}]),
    );
    let give = json!([
        {"action": "file_upload", "target": reference(&read, "Photo"), "paths": ["note.txt"]},
        {"action": "wait", "duration": 0.2}
    ]);
    let look = json!([{"action": "get_page_text"}]);

    // Leave to operate the site is not leave to send it a file.
    let refused = fixture.act(&[AllowForSession, Deny], give.clone());
    assert!(refused.contains("did not allow the files"), "{refused}");
    let asked = fixture.asked();
    for part in ["note.txt", "meet at noon", home.as_str()] {
        assert!(asked.contains(part), "{part} in {asked}");
    }
    assert!(fixture.act(&[], look.clone()).contains("none"));

    // An answer for the session counts once.
    for _ in 0..2 {
        fixture.act(&[AllowForSession], give.clone());
        let got = fixture.act(&[], look.clone());
        assert!(got.contains("got meet at noon"), "{got}");
    }
    // The page keeps what the user saw, whatever becomes of the file.
    std::fs::write(&note, "changed").unwrap();
    let again = json!([
        {"action": "left_click", "target": reference(&read, "\"Again\"")},
        {"action": "wait", "duration": 0.2},
        {"action": "get_page_text"}
    ]);
    let kept = fixture.act(&[], again);
    assert!(kept.contains("got meet at noon"), "{kept}");

    // Nobody is there to be asked.
    fixture.control = TaskControl::default();
    let refused = fixture.act(&[], give);
    assert!(refused.contains("no one can answer"), "{refused}");
}

#[test]
fn a_frame_of_another_site_is_not_read_shown_or_operated() {
    let other = Server::start(vec![page(
        "/",
        "<body style='background:#f00;margin:0'><button style='width:100%;height:100%' onclick='fetch(`/clicked`)'>inner secret</button>",
    )]);
    let hosts = [("shop", "other"), ("a.shop", "b.shop")];
    for (outer, inner) in hosts {
        let shop = Server::start(vec![page(
            "/",
            &format!(
                "<title>Shop</title><style>body{{margin:0}}iframe{{position:absolute;left:100px;top:100px;width:300px;height:200px;border:0}}</style>
<p>outer text</p><iframe src='{}'></iframe><button style='position:absolute;top:400px' onclick='document.querySelector(`iframe`).focus()'>Focus</button>",
                origin(inner, &other)
            ),
        )]);
        let Some(fixture) = Fixture::open(&[&other, &shop]) else {
            return;
        };
        let seen = fixture.call(
            &[AllowForSession],
            json!([
                open(origin(outer, &shop)),
                {"action": "read_page"},
                {"action": "screenshot"},
                {"action": "zoom", "region": [80, 80, 240, 180]}
            ]),
        );
        let text = seen.as_str().to_string();
        assert!(text.contains("outer text"), "{inner}: {text}");
        assert!(!text.contains("inner secret"), "{inner}: {text}");
        assert_eq!(seen.images().len(), 2);
        for picture in seen.images() {
            let file = fixture.dir.path().join("images").join(&picture.file);
            let picture = image::load_from_memory(&std::fs::read(file).unwrap()).unwrap();
            let is_red = |pixel: &image::Rgb<u8>| pixel[0] > 200 && pixel[1] < 60;
            assert!(!picture.to_rgb8().pixels().any(is_red), "{inner}: shown");
        }
        let clicked = fixture.act(
            &[AllowForSession],
            json!([{"action": "left_click", "target": {"x": 200, "y": 200}}]),
        );
        assert!(clicked.contains("frame of another site"), "{clicked}");
        let typed = fixture.act(
            &[],
            json!([
                {"action": "left_click", "target": reference(&text, "\"Focus\"")},
                {"action": "key", "text": "Enter"}
            ]),
        );
        assert!(typed.contains("focus is in a frame"), "{typed}");
        let clicks = other.asked.lock().unwrap().clone();
        assert!(!clicks.contains(&"/clicked".to_string()), "{clicks:?}");
    }
}

#[test]
fn a_password_a_script_and_a_download_are_refused() {
    let shop = Server::start(vec![
        page(
            "/",
            "<title>Login</title><label>User <input></label><label>Password <input type=password></label><a href=/file>File</a>",
        ),
        (
            "/file",
            "Content-Disposition: attachment; filename=got.bin\r\n".into(),
            "data".into(),
        ),
    ]);
    let Some(fixture) = Fixture::open(&[&shop]) else {
        return;
    };
    let page = fixture.act(
        &[AllowForSession],
        json!([open(origin("shop", &shop)), {"action": "read_page"}]),
    );
    let (user, password) = (
        reference(&page, "\"User\""),
        reference(&page, "\"Password\""),
    );
    let typed = fixture.act(
        &[AllowForSession],
        json!([
            {"action": "left_click", "target": user},
            {"action": "type", "text": "花子"},
            {"action": "left_click", "target": password},
            {"action": "type", "text": "hunter2"}
        ]),
    );
    assert!(typed.contains("Action 4 of 4"), "{typed}");
    assert!(typed.contains("password field"), "{typed}");
    let set = json!([{"action": "form_input", "target": password, "value": "hunter2"}]);
    assert!(fixture.act(&[], set).contains("password field"));
    let script = json!([{"action": "javascript_exec", "text": "document.cookie"}]);
    assert!(fixture.act(&[], script).contains("not on the web"));

    fixture.act(
        &[],
        json!([
            {"action": "left_click", "target": reference(&page, "\"File\"")},
            {"action": "wait", "duration": 0.5}
        ]),
    );
    assert!(shop.asked.lock().unwrap().contains(&"/file".to_string()));
    let mut waiting = vec![fixture.dir.path().to_path_buf()];
    while let Some(dir) = waiting.pop() {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            if entry.file_type().unwrap().is_dir() {
                waiting.push(entry.path());
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.contains("got.bin"), "{name}");
        }
    }
}

#[test]
fn this_machine_and_the_gateway_stay_out_of_reach_of_the_web() {
    let local = Server::start(vec![page("/", "<title>Local</title>private")]);
    let gateway = Server::start(vec![(
        "/",
        "Socium-Gateway: 1\r\n".into(),
        "<title>Gateway</title>Allow once".into(),
    )]);
    let shop = Server::start(vec![page(
        "/",
        &format!(
            "<title>Shop</title><a href=http://{0}/>Local</a><img src=http://{0}/img><iframe src=http://{0}/frame></iframe>
<script>fetch('http://{0}/fetch', {{mode: 'no-cors'}}).catch(() => 0); new WebSocket('ws://{0}/socket')</script>",
            local.address
        ),
    )]);
    let Some(fixture) = Fixture::open(&[&gateway, &shop]) else {
        return;
    };
    let page = fixture.act(
        &[AllowForSession],
        json!([open(origin("shop", &shop)), {"action": "wait", "duration": 0.5}, {"action": "read_page"}]),
    );
    let clicked = fixture.act(
        &[AllowForSession],
        json!([
            {"action": "left_click", "target": reference(&page, "\"Local\"")},
            {"action": "wait", "duration": 0.3}
        ]),
    );
    assert!(clicked.contains("private network"), "{clicked}");
    assert_eq!(local.asked(), 0, "{:?}", local.asked.lock().unwrap());

    let refused = fixture.act(&[AllowOnce], json!([open(origin("gateway", &gateway))]));
    assert!(refused.contains("Socium's own gateway"), "{refused}");
    let text = fixture.act(&[], json!([{"action": "list_tabs"}]));
    assert!(!text.contains("titled \"Gateway\""), "{text}");
}

#[test]
fn the_settings_decide_without_the_user() {
    let shop = Server::start(vec![page("/", "<title>Shop</title>")]);
    let bad = Server::start(vec![page("/", "<title>Bad</title>")]);
    let settings = BrowserSettings {
        allow_origins: vec![origin("shop", &shop)],
        deny_origins: vec![origin("bad", &bad)],
        ..BrowserSettings::default()
    };
    let Some(mut fixture) = Fixture::open_with(settings, &[&shop, &bad]) else {
        return;
    };
    // As in a run where nobody can answer.
    fixture.control = TaskControl::default();
    let opened = fixture.act(&[], json!([open(origin("shop", &shop))]));
    assert!(opened.contains("titled \"Shop\""), "{opened}");
    let denied = fixture.act(&[], json!([open(origin("bad", &bad))]));
    assert!(denied.contains("deny_origins"), "{denied}");
    let unknown = fixture.act(&[], json!([open(origin("new", &bad))]));
    assert!(unknown.contains("no one can answer here"), "{unknown}");
    assert_eq!(bad.asked(), 0);

    fixture.browser.set_web(None).unwrap();
    let off = fixture.act(&[], json!([open(origin("shop", &shop))]));
    assert!(off.contains("turn the web on with /browser"), "{off}");
}

#[test]
fn between_calls_the_pages_are_the_users() {
    let login = Server::start(vec![page("/", "<title>Login</title>one-time code")]);
    let shop = Server::start(vec![page(
        "/",
        &format!(
            "<title>Shop</title><script>setTimeout(() => location = '{}', 1500)</script>",
            origin("login", &login)
        ),
    )]);
    let Some(fixture) = Fixture::open(&[&login, &shop]) else {
        return;
    };
    fixture.act(&[AllowForSession], json!([open(origin("shop", &shop))]));
    // As when the user logs in, which leads to another site.
    assert!(login.is_asked(), "the user's page stood still");
    let refused = fixture.act(&[Deny], json!([{"action": "get_page_text"}]));
    assert!(refused.contains("which you may not read yet"), "{refused}");
    assert!(!refused.contains("one-time code"), "{refused}");
    assert!(!refused.contains("Login"), "{refused}");
}

#[test]
fn a_tab_of_the_user_is_left_alone() {
    let mail = Server::start(vec![page("/", "<title>Mail</title>private")]);
    let shop = Server::start(vec![page("/", "<title>Shop</title>")]);
    let Some(fixture) = Fixture::open(&[&mail, &shop]) else {
        return;
    };
    fixture.act(&[AllowForSession], json!([open(origin("shop", &shop))]));
    let web = fixture.browser.web().unwrap();
    let connection = web
        .slot
        .running
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .connection()
        .clone();
    let url = origin("mail", &mail);
    connection
        .call(
            None,
            "Target.createTarget",
            json!({"url": url}),
            CALL_PATIENCE,
            &|| false,
        )
        .unwrap();
    assert!(mail.is_asked(), "the user's tab stood still");
    let tabs = fixture.act(&[], json!([{"action": "list_tabs"}]));
    assert_eq!(tabs.matches("- tab ").count(), 1, "{tabs}");
    assert!(!tabs.contains("mail"), "{tabs}");
}

#[test]
fn a_login_lasts_and_one_socium_uses_the_profile_at_a_time() {
    let shop = Server::start(vec![
        (
            "/in",
            "Set-Cookie: who=me; Max-Age=9999\r\n".into(),
            "<title>In</title>".into(),
        ),
        page(
            "/",
            "<title>Shop</title><p id=who></p><script>who.textContent = 'cookie ' + document.cookie</script>",
        ),
    ]);
    let Some(fixture) = Fixture::open(&[&shop]) else {
        return;
    };
    let home = origin("shop", &shop);
    fixture.act(&[AllowForSession], json!([open(format!("{home}/in"))]));
    let profile = fixture.dir.path().join("state/browser-profile");
    let taken = Profile::kept(&profile).err().unwrap().to_string();
    assert!(taken.contains("another Socium uses it"), "{taken}");

    fixture.browser.set_web(None).unwrap();
    drop(Profile::kept(&profile).unwrap());
    fixture.browser.set_web(Some(Isolated)).unwrap();
    let back = fixture.act(&[], json!([open(&home), {"action": "get_page_text"}]));
    assert!(back.contains("cookie who=me"), "{back}");

    std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o755)).unwrap();
    let open_to_all = Profile::kept(&profile).err().unwrap().to_string();
    assert!(open_to_all.contains("chmod 700"), "{open_to_all}");
}

#[test]
fn a_profile_is_free_at_once_even_if_a_new_process_still_holds_its_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile");
    let profile = Profile::kept(&path).unwrap();
    let Profile::Kept { lock, .. } = &profile else {
        panic!("not kept");
    };
    // What a process started meanwhile has until it runs its program.
    let _copy = lock.try_clone().unwrap();
    assert!(Profile::kept(&path).is_err());
    drop(profile);
    assert!(Profile::kept(&path).is_ok());
}

#[test]
fn the_users_chrome_lends_its_logins_and_keeps_its_tabs() {
    let mail = Server::start(vec![
        page("/", "<title>Mail</title>private"),
        page("/next", "<title>Next</title>private"),
    ]);
    let shop = Server::start(vec![
        (
            "/in",
            "Set-Cookie: who=me; Max-Age=9999\r\n".into(),
            "<title>In</title>".into(),
        ),
        page(
            "/",
            "<title>Shop</title><p id=who></p><script>who.textContent = 'cookie ' + document.cookie</script>",
        ),
    ]);
    let settings = BrowserSettings::default();
    let Some(fixture) = Fixture::open_as(Attached, settings, &[&mail, &shop]) else {
        return;
    };
    let home = origin("shop", &shop);
    let inbox = fixture.open_as_user(&origin("mail", &mail));
    fixture.open_as_user(&format!("{home}/in"));
    assert!(mail.is_asked() && shop.is_asked());

    let read = fixture.act(
        &[AllowForSession],
        json!([open(&home), {"action": "get_page_text"}, {"action": "list_tabs"}]),
    );
    assert!(read.contains("cookie who=me"), "{read}");
    assert!(
        fixture
            .asked()
            .contains("in your own Chrome, with your logins")
    );
    assert_eq!(read.matches("- tab ").count(), 1, "{read}");
    assert!(!read.contains("mail."), "{read}");

    // The user's pages go on as before, and what they open is theirs.
    let next = "Boolean(window.open('/next'))";
    assert_eq!(fixture.run_as_user(&inbox, next), true);
    assert!(mail.is_asked_for("/next"), "the user's new tab stood still");
    let tabs = fixture.act(&[], json!([{"action": "new_tab"}]));
    assert_eq!(tabs.matches("- tab ").count(), 2, "{tabs}");
    assert!(!tabs.contains("mail."), "{tabs}");

    // Without Socium's tabs, the next call gets a new one.
    let targets = fixture.as_user(None, "Target.getTargets", json!({}));
    let own: Vec<String> = {
        let state = fixture.browser.web().unwrap().slot.world.lock();
        state.tabs.iter().map(|tab| tab.target.clone()).collect()
    };
    for target in &own {
        fixture.as_user(None, "Target.closeTarget", json!({"targetId": target}));
    }
    // Chrome also lists parts of its own window.
    let count = |targets: &Value| {
        let all = targets["targetInfos"].as_array().unwrap();
        all.iter().filter(|one| one["type"] == "page").count()
    };
    let world = fixture.browser.web().unwrap().slot.world.clone();
    assert!(world.wait(CALL_PATIENCE, &fixture.control, |state| {
        state.tabs.is_empty()
    }));
    let back = fixture.act(&[], json!([open(&home), {"action": "get_page_text"}]));
    assert!(back.contains("cookie who=me"), "{back}");

    // Socium lets go, and nothing of the user's Chrome ends with it.
    fixture.browser.set_web(None).unwrap();
    let after = fixture.as_user(None, "Target.getTargets", json!({}));
    assert_eq!(count(&after), count(&targets) - 1, "{after}");
    let later = "Boolean(window.open('/next?later'))";
    assert_eq!(fixture.run_as_user(&inbox, later), true);
    assert!(mail.is_asked_for("/next?later"), "their Chrome stood still");
}

#[test]
fn only_what_the_user_downloads_reaches_their_disk() {
    let file = |path| {
        (
            path,
            "Content-Disposition: attachment; filename=got.txt\r\n".to_string(),
            "data".to_string(),
        )
    };
    let shop = Server::start(vec![
        page(
            "/",
            "<title>Shop</title><a href=/file>File</a> <a href=/page download=page.txt>Attribute</a>
             <a id=blob download=blob.txt>Blob</a>
             <script>blob.href = URL.createObjectURL(new Blob(['x'.repeat(9000000)]))</script>",
        ),
        page("/page", "<title>Page</title>"),
        file("/file"),
        file("/users"),
    ]);
    let settings = BrowserSettings::default();
    let Some(fixture) = Fixture::open_as(Attached, settings, &[&shop]) else {
        return;
    };
    let downloads = fixture.dir.path().join("Downloads");
    std::fs::create_dir(&downloads).unwrap();
    // Where a Chrome without a window saves, which is otherwise nowhere.
    let save = json!({"behavior": "allow", "downloadPath": downloads});
    fixture.as_user(None, "Browser.setDownloadBehavior", save);
    let home = origin("shop", &shop);
    let page = fixture.act(
        &[AllowForSession],
        json!([open(&home), {"action": "read_page"}]),
    );
    let mut answers = vec![AllowForSession];
    for label in ["\"File\"", "\"Attribute\"", "\"Blob\""] {
        let done = fixture.act(
            &std::mem::take(&mut answers),
            json!([
                {"action": "left_click", "target": reference(&page, label)},
                {"action": "wait", "duration": 0.5}
            ]),
        );
        assert!(done.contains("a download, which"), "{label}: {done}");
        assert!(done.contains("titled \"Shop\""), "{label}: {done}");
    }
    assert!(shop.is_asked_for("/file"));

    fixture.open_as_user(&format!("{home}/users"));
    assert!(shop.is_asked_for("/users"));
    let saved = || -> Vec<String> {
        std::fs::read_dir(&downloads)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    };
    let until = Instant::now() + CALL_PATIENCE;
    while saved() != ["got.txt"] && Instant::now() < until {
        fixture.as_user(None, "Browser.getVersion", json!({}));
    }
    assert_eq!(saved(), ["got.txt"]);
}

#[test]
fn the_users_chrome_is_named_when_it_cannot_be_reached() {
    let settings = BrowserSettings::default();
    let Some(mut fixture) = Fixture::open_as(Isolated, settings, &[]) else {
        return;
    };
    let empty = fixture.dir.path().join("config/google-chrome");
    fixture.browser.web.as_mut().unwrap().data_dirs = vec![empty];
    fixture.browser.set_web(Some(Attached)).unwrap();
    let refused = fixture.act(&[], json!([open("https://shop.example/")]));
    assert!(
        refused.contains("chrome://inspect/#remote-debugging"),
        "{refused}"
    );
}

#[test]
fn the_workspace_and_the_web_are_open_side_by_side() {
    let shop = Server::start(vec![page("/", "<title>Shop</title>")]);
    let Some(fixture) = Fixture::open(&[&shop]) else {
        return;
    };
    std::fs::write(fixture.dir.path().join("index.html"), "<title>Mine</title>").unwrap();
    let mine = Site::open(fixture.dir.path(), ".", &PathPatterns::new(&[".env"])).unwrap();
    fixture.browser.work.world.lock().site = Some(mine);
    let first = fixture.act(&[], json!([open("http://workspace.localhost/")]));
    assert!(
        first.contains("Tab 1 is at http://workspace.localhost/"),
        "{first}"
    );
    let second = fixture.act(&[AllowForSession], json!([open(origin("shop", &shop))]));
    assert!(second.contains("Tab 2 is at"), "{second}");
    let back = fixture.act(&[], json!([{"action": "get_page_text", "tab_id": 1}]));
    assert!(back.contains("titled \"Mine\""), "{back}");
    // A page of the workspace still reaches no site.
    let out = fixture.act(
        &[],
        json!([{"action": "javascript_exec", "text": format!("await fetch('{}').then(() => 'reached', () => 'refused')", origin("shop", &shop))}]),
    );
    assert!(out.contains("refused") && !out.contains("reached"), "{out}");
}
