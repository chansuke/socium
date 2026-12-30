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
    dir: tempfile::TempDir,
    browser: BrowserControl,
    control: TaskControl,
    /// How the user answers, first to last; nobody is there without any.
    answers: RefCell<Vec<ApprovalAnswer>>,
    asked: RefCell<Vec<String>>,
}

use ApprovalAnswer::{AllowForSession, AllowOnce, Deny};

impl Fixture {
    /// `None` without a Chrome to test with.
    fn open(servers: &[&Server]) -> Option<Self> {
        Self::open_with(BrowserSettings::default(), servers)
    }

    fn open_with(settings: BrowserSettings, servers: &[&Server]) -> Option<Self> {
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
        browser.set_web(true).unwrap();
        let control = TaskControl::default();
        control.enable_interactive_approval();
        Some(Self {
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
}

fn page(path: &'static str, body: &str) -> (&'static str, String, String) {
    (path, String::new(), body.into())
}

fn open(url: impl std::fmt::Display) -> Value {
    json!({"action": "navigate", "url": url.to_string()})
}

#[test]
fn no_site_gets_a_request_before_the_user_allows_it() {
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
    let Some(fixture) = Fixture::open(&[&other, &shop]) else {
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

    fixture.browser.set_web(false).unwrap();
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
        .chrome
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

    fixture.browser.set_web(false).unwrap();
    drop(Profile::kept(&profile).unwrap());
    fixture.browser.set_web(true).unwrap();
    let back = fixture.act(&[], json!([open(&home), {"action": "get_page_text"}]));
    assert!(back.contains("cookie who=me"), "{back}");

    std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o755)).unwrap();
    let open_to_all = Profile::kept(&profile).err().unwrap().to_string();
    assert!(open_to_all.contains("chmod 700"), "{open_to_all}");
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
