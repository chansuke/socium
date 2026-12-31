//! The browser tools against a real Chrome. They are skipped where there is
//! none, as in a Nix build, unless SOCIUM_REQUIRE_CHROME is set.
use super::*;
use crate::conversation::ToolContent;
use std::net::{TcpListener, UdpSocket};

const PAGE: &str = r#"<!doctype html><title>予定表</title><h1>予定</h1>
<label>Name <input id=n></label>
<label>Pick <select id=s><option>one<option>two</select></label>
<label><input type=checkbox id=c>Agree</label>
<label>Password <input type=password id=p value=hunter2></label>
<button onclick="out.textContent = [n.value, s.value, c.checked, event.isTrusted].join(' / ')">Save</button>
<a href=/next.html>Next page</a> <a href=/next.html target=_blank>In a tab</a>
<button onclick="out.textContent = confirm('Sure?')">Ask</button>
<p id=out></p>
<div style="display:none">hidden words</div>
<div style="position:relative;height:40px"><button style="position:absolute;inset:0">Under</button><div id=cover style="position:absolute;inset:0;background:#eee"></div></div>
<iframe srcdoc="<button onclick='this.textContent=`pressed`'>In frame</button>"></iframe>
<p id=late></p><script type=module src=/app.js></script>"#;

struct Fixture {
    workspace: tempfile::TempDir,
    images: tempfile::TempDir,
    browser: BrowserControl,
    sensitive: PathPatterns,
}

/// `None` without a Chrome to test with.
pub(crate) fn browser_for_tests(runtime: &Path) -> Option<BrowserControl> {
    browser_with(&BrowserSettings::default(), runtime)
}

pub(super) fn browser_with(settings: &BrowserSettings, runtime: &Path) -> Option<BrowserControl> {
    let path = format!(
        "{}:/usr/bin:/opt/google/chrome",
        crate::host::process_env("PATH").unwrap_or_default()
    );
    let browser = BrowserControl::new(settings, Path::new("/nonexistent"), &|name| match name {
        "PATH" => Some(path.clone()),
        "XDG_RUNTIME_DIR" => Some(runtime.display().to_string()),
        _ => None,
    });
    assert!(
        browser.program.is_some() || crate::host::process_env("SOCIUM_REQUIRE_CHROME").is_none(),
        "Chrome is required but was not found"
    );
    browser.program.is_some().then_some(browser)
}

impl Fixture {
    /// `None` without a Chrome to test with.
    fn open(files: &[(&str, &str)]) -> Option<Self> {
        Self::open_with(&BrowserSettings::default(), files)
    }

    fn open_with(settings: &BrowserSettings, files: &[(&str, &str)]) -> Option<Self> {
        let workspace = tempfile::tempdir().unwrap();
        let browser = browser_with(settings, &workspace.path().join("run"))?;
        for (name, text) in files {
            std::fs::write(workspace.path().join(name), text).unwrap();
        }
        let fixture = Self {
            workspace,
            images: tempfile::tempdir().unwrap(),
            browser,
            sensitive: PathPatterns::new(&[".env"]),
        };
        fixture
            .call(BROWSER_FILES_TOOL_NAME, json!({"directory": "."}), false)
            .unwrap();
        Some(fixture)
    }

    fn call(&self, name: &str, input: Value, sees: bool) -> Result<ToolContent, ToolError> {
        let images = ImageStore::new(self.images.path().to_path_buf());
        self.browser.run(
            name,
            BrowserCall {
                workspace_root: self.workspace.path(),
                tool_use_id: "call",
                input: &input,
                control: &TaskControl::default(),
                images: sees.then_some(&images),
                sensitive: &self.sensitive,
            },
            &mut |_| {},
        )
    }

    fn act(&self, actions: Value) -> String {
        self.call(BROWSER_TOOL_NAME, json!({"actions": actions}), true)
            .unwrap()
            .as_str()
            .to_string()
    }
}

/// The name the model would use for the element on the line with `label`.
pub(super) fn reference(page: &str, label: &str) -> Value {
    let line = page
        .lines()
        .find(|line| line.contains(label) && line.contains("[ref_"))
        .unwrap_or_else(|| panic!("no {label} in {page}"));
    let name = line.rsplit_once('[').unwrap().1.trim_end_matches(']');
    json!({"type": "ref", "ref": name})
}

const HOME: &str = "http://workspace.localhost/";

#[test]
fn a_page_of_the_workspace_is_read_and_operated_by_the_names_it_was_given() {
    let files = [
        ("index.html", PAGE),
        (
            "app.js",
            "late.textContent = 'module ran, secure ' + isSecureContext",
        ),
        ("next.html", "<title>Next</title><p>Arrived"),
    ];
    let Some(fixture) = Fixture::open(&files) else {
        return;
    };
    let page = fixture.act(json!([{"action": "navigate", "url": HOME}, {"action": "read_page"}]));
    assert!(page.contains("module ran, secure true"), "{page}");
    assert!(page.contains("In frame"), "{page}");
    assert!(page.contains("titled \"予定表\""), "{page}");
    assert!(!page.contains("hidden words"), "{page}");
    assert!(!page.contains("hunter2"), "{page}");

    let done = fixture.act(json!([
        {"action": "left_click", "target": reference(&page, "textbox \"Name\"")},
        {"action": "type", "text": "佐藤 花子 🌸"},
        {"action": "form_input", "target": reference(&page, "\"Pick\""), "value": "two"},
        {"action": "form_input", "target": reference(&page, "\"Agree\""), "value": true},
        {"action": "left_click", "target": reference(&page, "\"Save\"")},
        {"action": "left_click", "target": reference(&page, "\"In frame\"")},
        {"action": "read_page"}
    ]));
    assert!(done.contains("佐藤 花子 🌸 / two / true / true"), "{done}");
    assert!(done.contains("\"pressed\""), "{done}");
    // Names stay the same while the page does.
    assert_eq!(reference(&done, "\"Save\""), reference(&page, "\"Save\""));

    let covered = fixture.act(json!([
        {"action": "left_click", "target": reference(&page, "\"Under\"")},
        {"action": "wait", "duration": 0}
    ]));
    assert!(covered.contains("covered by div \"#cover\""), "{covered}");
    assert!(covered.contains("after it were not run"), "{covered}");

    let asked = fixture.act(json!([
        {"action": "left_click", "target": reference(&page, "\"Ask\"")},
        {"action": "get_page_text"}
    ]));
    assert!(asked.contains("confirm \"Sure?\" was dismissed"), "{asked}");

    let next = fixture.act(json!([
        {"action": "left_click", "target": reference(&page, "\"In a tab\"")},
        {"action": "list_tabs"},
        {"action": "get_page_text"}
    ]));
    assert!(next.contains("tab 2 (active)"), "{next}");
    assert!(next.contains("Arrived"), "{next}");
    let gone = fixture.act(json!([
        {"action": "close_tab", "tab_id": 2},
        {"action": "navigate", "url": format!("{HOME}next.html")},
        {"action": "left_click", "target": reference(&page, "\"Save\"")}
    ]));
    assert!(gone.contains("stale"), "{gone}");
    let back = fixture.act(json!([{"action": "navigate", "url": "back"}]));
    assert!(back.contains("予定表"), "{back}");
}

#[test]
fn an_element_far_down_the_page_gets_the_click_unless_it_is_covered() {
    let page = r#"<title>Long</title><div style="height:1500px"></div>
<button onclick="out.textContent = 'sent'">Send</button>
<div style="position:relative;height:40px"><button style="position:absolute;inset:0">Under</button><div id=cover style="position:absolute;inset:0;background:#eee"></div></div>
<iframe style="height:200px" srcdoc="<div style='height:900px'></div><button onclick='this.textContent=`pressed`'>In frame</button>"></iframe>
<p id=out></p>"#;
    let Some(fixture) = Fixture::open(&[("index.html", page)]) else {
        return;
    };
    let read = fixture.act(json!([{"action": "navigate", "url": HOME}, {"action": "read_page"}]));
    let clicked = fixture.act(json!([
        {"action": "left_click", "target": reference(&read, "\"Send\"")},
        {"action": "left_click", "target": reference(&read, "\"In frame\"")},
        {"action": "read_page"}
    ]));
    assert!(clicked.contains("sent"), "{clicked}");
    assert!(clicked.contains("\"pressed\""), "{clicked}");
    let covered = fixture.act(json!([
        {"action": "left_click", "target": reference(&read, "\"Under\"")}
    ]));
    assert!(covered.contains("covered by div \"#cover\""), "{covered}");
}

/// Forms a model that does not know Anthropic's tool wrote in a real run.
#[test]
fn an_element_can_be_named_in_the_ways_models_write_it() {
    let Some(fixture) = Fixture::open(&[("index.html", PAGE)]) else {
        return;
    };
    let read = fixture.act(json!([{"action": "navigate", "url": HOME}, {"action": "read_page"}]));
    let named = |label: &str| reference(&read, label)["ref"].clone();
    let done = fixture.act(json!([
        {"action": "form_input", "ref": named("textbox \"Name\""), "value": "A"},
        {"action": "form_input", "target": {"ref": named("\"Pick\"")}, "value": "two"},
        {"action": "left_click", "ref": named("\"Save\"")},
        {"action": "left_click", "target": {"x": 5, "y": 5}},
        {"action": "get_page_text"}
    ]));
    assert!(done.contains("A / two / false / true"), "{done}");
    for target in [
        json!({}),
        json!({"ref": "ref_1", "x": 5, "y": 5}),
        json!({"type": "coordinate", "ref": "ref_1"}),
        json!({"x": 5}),
    ] {
        let actions = json!({"actions": [{"action": "left_click", "target": target}]});
        let refused = fixture.call(BROWSER_TOOL_NAME, actions, true).unwrap_err();
        assert!(refused.to_string().contains("A target is"), "{refused}");
    }
}

#[test]
fn the_model_chooses_the_answer_to_a_dialog_for_one_call() {
    let page = r#"<title>Ask</title><button onclick="out.textContent = 'confirm ' + confirm('Sure?')">Ask</button>
<button onclick="out.textContent = 'prompt ' + prompt('Who?', 'nobody')">Who</button><p id=out></p>"#;
    let Some(fixture) = Fixture::open(&[("index.html", page)]) else {
        return;
    };
    let read = fixture.act(json!([{"action": "navigate", "url": HOME}, {"action": "read_page"}]));
    let ask = reference(&read, "button \"Ask\"");
    let who = reference(&read, "button \"Who\"");
    let click = |target: &Value| json!({"action": "left_click", "target": target});
    let text = json!({"action": "get_page_text"});

    let refused = fixture.act(json!([click(&ask), text]));
    assert!(refused.contains("confirm false"), "{refused}");
    assert!(refused.contains("on_dialog"), "{refused}");

    let accept = json!({"action": "on_dialog", "value": true});
    let accepted = fixture.act(json!([accept, click(&ask), text, click(&who), text]));
    assert!(accepted.contains("confirm true"), "{accepted}");
    assert!(
        accepted.contains("confirm \"Sure?\" was accepted"),
        "{accepted}"
    );
    assert!(accepted.contains("prompt nobody"), "{accepted}");
    // A real model quoted the value.
    let named = json!({"action": "on_dialog", "value": "true", "text": "花子"});
    let named = fixture.act(json!([named, click(&who), text]));
    assert!(named.contains("prompt 花子"), "{named}");

    let later = fixture.act(json!([click(&ask), text]));
    assert!(later.contains("confirm false"), "{later}");
}

#[test]
fn dialogs_are_accepted_for_the_one_call_after_the_model_said_so() {
    let page = "<button onclick=\"out.textContent = 'said ' + confirm('Sure?')\">Ask</button><p id=out></p>";
    let Some(fixture) = Fixture::open(&[("index.html", page)]) else {
        return;
    };
    let shown = fixture.act(json!([{"action": "navigate", "url": HOME}, {"action": "read_page"}]));
    let ask = json!([{"action": "left_click", "target": reference(&shown, "\"Ask\"")}, {"action": "get_page_text"}]);
    let set = |input| fixture.call(BROWSER_FILES_TOOL_NAME, input, false);
    set(json!({"accept_dialogs": true})).unwrap();
    let accepted = fixture.act(ask.clone());
    assert!(accepted.contains("said true"), "{accepted}");
    let dismissed = fixture.act(ask);
    assert!(dismissed.contains("said false"), "{dismissed}");
    assert!(set(json!({})).is_err());
}

#[test]
fn a_url_opens_without_its_scheme_and_a_tab_by_its_name_as_text() {
    let Some(fixture) = Fixture::open(&[("index.html", "<p>home")]) else {
        return;
    };
    let read = fixture.act(json!([
        {"action": "navigate", "url": "workspace.localhost/"},
        {"action": "get_page_text", "tab_id": "1"}
    ]));
    assert!(read.contains("home"), "{read}");
}

/// Says which files each of its fields got, and what is in them.
const UPLOADS: &str = r#"<title>Send</title>
<label>One <input type=file id=one></label><label>Many <input type=file id=many multiple></label>
<input type=file id=unseen style="display:none"><button onclick="unseen.click()">Attach</button>
<button>Nothing</button><p id=out></p>
<script>for (const field of document.querySelectorAll('input')) field.onchange = async () => {
  const got = [];
  for (const file of field.files) got.push(file.name + '=' + await file.text());
  out.textContent = field.id + ' got ' + got.join(' and ');
}</script>"#;

#[test]
fn a_page_gets_the_files_the_model_names_but_no_private_one() {
    let files = [
        ("index.html", UPLOADS),
        ("名簿.csv", "Sato"),
        ("b.txt", "bee"),
        (".env", "KEY=1"),
    ];
    let Some(fixture) = Fixture::open(&files) else {
        return;
    };
    let page = fixture.act(json!([{"action": "navigate", "url": HOME}, {"action": "read_page"}]));
    let give = |label: &str, paths: Value| {
        fixture.act(json!([
            {"action": "file_upload", "target": reference(&page, label), "paths": paths},
            {"action": "wait", "duration": 0.2},
            {"action": "get_page_text"}
        ]))
    };
    let one = give("One", json!(["名簿.csv"]));
    assert!(one.contains("one got 名簿.csv=Sato"), "{one}");
    let absolute = fixture.workspace.path().join("b.txt");
    let many = give("Many", json!(["名簿.csv", absolute]));
    assert!(
        many.contains("many got 名簿.csv=Sato and b.txt=bee"),
        "{many}"
    );
    let behind = give("\"Attach\"", json!(["b.txt"]));
    assert!(behind.contains("unseen got b.txt=bee"), "{behind}");

    let refused = [
        ("One", json!(["b.txt", "名簿.csv"]), "takes one file"),
        ("One", json!([".env"]), "kept from pages"),
        ("One", json!(["../elsewhere"]), "kept from pages"),
        ("One", json!([]), "needs paths"),
        ("\"Nothing\"", json!(["b.txt"]), "asked for no file"),
    ];
    for (label, paths, why) in refused {
        let refused = give(label, paths);
        assert!(refused.contains(why), "{refused}");
    }
}

/// What the stop check of a turn relies on.
#[test]
fn a_file_counts_as_shown_only_as_it_was_when_a_page_loaded_it() {
    let files = [
        (
            "index.html",
            "<title>Home</title><script src=/app.js></script>",
        ),
        ("app.js", "1"),
        ("server.js", "1"),
    ];
    let Some(fixture) = Fixture::open(&files) else {
        return;
    };
    let shown = |name: &str| {
        fixture
            .browser
            .has_shown(&fixture.workspace.path().join(name))
    };
    assert!(!shown("index.html"));
    let open = json!([{"action": "navigate", "url": HOME}]);
    fixture.act(open.clone());
    assert!(shown("index.html") && shown("./app.js"));
    assert!(!shown("server.js") && !shown("missing.js") && !shown(""));

    std::fs::write(fixture.workspace.path().join("app.js"), "22").unwrap();
    assert!(!shown("app.js") && shown("index.html"));
    fixture.act(open);
    assert!(shown("app.js"));
}

#[test]
fn a_screenshot_goes_only_to_a_model_that_sees() {
    let Some(fixture) = Fixture::open(&[("index.html", PAGE)]) else {
        return;
    };
    let actions = json!({"actions": [
        {"action": "navigate", "url": HOME},
        {"action": "screenshot"},
        {"action": "zoom", "region": [0, 0, 320, 200]}
    ]});
    let seen = fixture
        .call(BROWSER_TOOL_NAME, actions.clone(), true)
        .unwrap();
    let sizes: Vec<_> = seen
        .images()
        .iter()
        .map(|image| (image.width, image.height))
        .collect();
    assert_eq!(sizes, [(1_280, 800), (1_280, 800)], "{}", seen.as_str());
    let blind = fixture.call(BROWSER_TOOL_NAME, actions, false).unwrap();
    assert!(blind.images().is_empty());
    assert_eq!(blind.completed(), Some(1));
}

#[test]
fn private_files_and_other_addresses_do_not_open() {
    let files = [("index.html", "<p>home"), (".env", "KEY=1")];
    let Some(fixture) = Fixture::open(&files) else {
        return;
    };
    let read = fixture.act(json!([
        {"action": "navigate", "url": format!("{HOME}.env")},
        {"action": "get_page_text"}
    ]));
    assert!(
        read.contains("Not found") && !read.contains("KEY"),
        "{read}"
    );
    for url in [
        "https://example.com/",
        "http://workspace.localhost.example.com/",
        "http://workspace.localhost:8080/",
        "http://workspace.localhost@example.com/",
        "file:///etc/hostname",
        "javascript:alert(1)",
        "chrome://version",
        "view-source:http://workspace.localhost/",
    ] {
        let refused = fixture.act(json!([{"action": "navigate", "url": url}]));
        assert!(refused.contains("Only pages of the workspace"), "{refused}");
    }
}

/// A server on this machine that answers by path, and counts what it is
/// asked.
pub(super) struct Server {
    pub(super) address: String,
    pub(super) asked: std::sync::Arc<Mutex<Vec<String>>>,
    arrived: std::sync::Arc<Condvar>,
}

impl Server {
    /// `pages` holds a path, extra header lines and a body for each.
    pub(super) fn start(pages: Vec<(&'static str, String, String)>) -> Self {
        use std::io::{BufRead as _, Write as _};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let asked = std::sync::Arc::new(Mutex::new(Vec::new()));
        let arrived = std::sync::Arc::new(Condvar::new());
        let (seen, pages) = (asked.clone(), std::sync::Arc::new(pages));
        let tell = arrived.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let (seen, pages, tell) = (seen.clone(), pages.clone(), tell.clone());
                // Chrome opens connections ahead and leaves them silent.
                std::thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let path = line.split(' ').nth(1).unwrap_or_default().to_string();
                    while reader.read_line(&mut line).unwrap_or(0) > 2 {}
                    let plain = path.split('?').next().unwrap_or_default();
                    let page = pages.iter().find(|page| page.0 == plain);
                    seen.lock().unwrap().push(path);
                    tell.notify_all();
                    let (headers, body) = match page {
                        Some((_, headers, body)) => (headers.as_str(), body.as_str()),
                        None => ("", ""),
                    };
                    let status = match (page, headers.contains("Location")) {
                        (None, _) => "404 Not Found",
                        (_, true) => "302 Found",
                        _ => "200 OK",
                    };
                    let _ = write!(
                        reader.get_mut(),
                        "HTTP/1.1 {status}\r\n{headers}Content-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        Self {
            address,
            asked,
            arrived,
        }
    }

    /// Whether a request comes within ten seconds, or has come.
    pub(super) fn is_asked(&self) -> bool {
        let asked = self.asked.lock().unwrap();
        let (asked, _) = self
            .arrived
            .wait_timeout_while(asked, Duration::from_secs(10), |asked| asked.is_empty())
            .unwrap();
        !asked.is_empty()
    }

    /// The same for one path.
    pub(super) fn is_asked_for(&self, path: &str) -> bool {
        let has_come = |asked: &Vec<String>| asked.iter().any(|one| one == path);
        let asked = self.asked.lock().unwrap();
        let (asked, _) = self
            .arrived
            .wait_timeout_while(asked, Duration::from_secs(10), |asked| !has_come(asked))
            .unwrap();
        has_come(&asked)
    }

    pub(super) fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

#[test]
fn a_server_on_localhost_opens_and_nothing_beyond_this_machine() {
    let api = Server::start(vec![(
        "/data",
        "Access-Control-Allow-Origin: *\r\n".into(),
        "42".into(),
    )]);
    let page = format!(
        "<title>App</title><p id=a></p><p id=b></p><a href=http://workspace.localhost/>Site</a><script>
fetch('http://{}/data').then(r => r.text(), e => 'no').then(t => a.textContent = 'api ' + t);
fetch('https://example.com/').then(() => 'reached', () => 'refused').then(t => b.textContent = 'out ' + t);
</script>",
        api.address
    );
    let app = Server::start(vec![("/", String::new(), page)]);
    let Some(fixture) = Fixture::open(&[("index.html", "<title>Home</title>")]) else {
        return;
    };
    let local = format!("http://{}/", app.address);
    fixture.act(json!([{"action": "navigate", "url": HOME}, {"action": "new_tab"}]));
    let opened = fixture.act(json!([
        {"action": "navigate", "url": local, "tab_id": 1},
        {"action": "get_page_text"},
        {"action": "list_tabs"}
    ]));
    assert!(opened.contains("started anew"), "{opened}");
    assert!(
        opened.contains("api 42") && opened.contains("out refused"),
        "{opened}"
    );
    assert!(
        opened.contains("reach only servers on localhost: https://example.com/"),
        "{opened}"
    );
    assert_eq!(opened.matches("- tab ").count(), 1, "{opened}");
    // The site has another browser, which pages cannot change to.
    let left = fixture.act(json!([
        {"action": "javascript_exec", "text": "document.querySelector('a').click()"},
        {"action": "wait", "duration": 0.3}
    ]));
    assert!(
        left.contains("localhost: http://workspace.localhost/"),
        "{left}"
    );

    // Back in the workspace, localhost is out of reach again.
    let before = (app.asked(), api.asked());
    let back = fixture.act(json!([
        {"action": "navigate", "url": HOME},
        {"action": "javascript_exec", "text": format!("await fetch('{local}').then(() => 'reached', () => 'refused')")},
        {"action": "javascript_exec", "text": format!("await new Promise(done => {{ const w = new WebSocket('ws://{}/'); w.onerror = () => done('closed'); w.onopen = () => done('opened') }})", app.address)}
    ]));
    assert!(back.contains("titled \"Home\""), "{back}");
    assert!(
        back.contains("refused") && back.contains("closed") && !back.contains("reached"),
        "{back}"
    );
    assert_eq!((app.asked(), api.asked()), before);

    let none = TcpListener::bind("127.0.0.1:0").unwrap();
    let free = none.local_addr().unwrap();
    drop(none);
    let failed = fixture.act(json!([{"action": "navigate", "url": format!("http://{free}/")}]));
    assert!(failed.contains("ask the user to start it"), "{failed}");
}

#[test]
fn a_page_of_the_workspace_connects_to_a_host_the_user_named_and_no_other() {
    let api = Server::start(vec![(
        "/data",
        "Access-Control-Allow-Origin: *\r\n".into(),
        "42".into(),
    )]);
    let settings = BrowserSettings {
        local_connect: vec!["127.0.0.1".into()],
        ..BrowserSettings::default()
    };
    let Some(fixture) = Fixture::open_with(&settings, &[("index.html", "<title>Home</title>")])
    else {
        return;
    };
    let port = api.address.rsplit(':').next().unwrap();
    let ask = |browser: &str, host: &str| {
        json!({"action": "javascript_exec", "text": format!(
            "await fetch('http://{host}:{port}/data').then(r => r.text(), () => 'none').then(t => '{browser} ' + t)"
        )})
    };
    let read = fixture.act(json!([
        {"action": "navigate", "url": HOME},
        ask("named", "127.0.0.1"),
        ask("other", "localhost"),
    ]));
    assert!(read.contains("named 42"), "{read}");
    assert!(read.contains("other none"), "{read}");
    assert_eq!(api.asked(), 1);
}

/// Its page has the approval buttons.
#[test]
fn the_gateway_of_socium_never_shows() {
    let gateway = Server::start(vec![(
        "/",
        "Socium-Gateway: 1\r\n".into(),
        "<title>Gateway</title>Allow once".into(),
    )]);
    let url = format!("http://{}/", gateway.address);
    let app = Server::start(vec![
        ("/away", format!("Location: {url}\r\n"), String::new()),
        (
            "/",
            String::new(),
            format!("<title>App</title><a href={url}>Go</a><iframe src={url}></iframe>"),
        ),
    ]);
    let Some(fixture) = Fixture::open(&[("index.html", "")]) else {
        return;
    };
    for url in [url.clone(), format!("http://{}/away", app.address)] {
        let refused = fixture.act(json!([{"action": "navigate", "url": url}]));
        assert!(refused.contains("did not open"), "{refused}");
        assert!(refused.contains("Socium's own gateway"), "{refused}");
    }
    let page = fixture.act(json!([
        {"action": "navigate", "url": format!("http://{}/", app.address)},
        {"action": "read_page", "filter": "all"},
        {"action": "javascript_exec", "text": "document.querySelector('a').click()"},
        {"action": "wait", "duration": 0.5},
        {"action": "read_page", "filter": "all"}
    ]));
    assert!(!page.contains("Allow once"), "{page}");
    assert!(gateway.asked() > 0, "the test asked nothing");
}

#[test]
fn the_model_reads_what_a_page_logged_and_asked_for() {
    let files = [
        (
            "index.html",
            r#"<title>Logs</title><script src=/missing.js></script><script>
console.log('ready', {n: 1, s: 'x'}, [1, 'two']); console.warn('token=00000000');
new Worker('/worker.js');
setTimeout(() => { throw new TypeError('late') }, 0);
</script>"#,
        ),
        ("worker.js", "console.log('from the worker')"),
    ];
    let Some(fixture) = Fixture::open(&files) else {
        return;
    };
    let opened = fixture
        .act(json!([{"action": "navigate", "url": HOME}, {"action": "wait", "duration": 0.5}]));
    assert!(opened.contains("New errors in the console: 2"), "{opened}");
    let read = fixture.act(json!([{"action": "read_console"}, {"action": "read_network"}]));
    for wanted in [
        "[log] ready {n: 1, s: \"x\"} [1, \"two\"] (http://workspace.localhost/:2)",
        "[warning] token=[redacted]",
        "[log] from the worker",
        "[error] Uncaught TypeError: late",
        "GET http://workspace.localhost/ 200 text/html",
        "GET http://workspace.localhost/missing.js 404",
        "GET http://workspace.localhost/worker.js 200 text/javascript",
    ] {
        assert!(read.contains(wanted), "no {wanted} in {read}");
    }
    assert!(!read.contains("New errors"), "{read}");
    let again = fixture.act(json!([{"action": "read_console"}, {"action": "read_network"}]));
    assert!(
        again.contains("Nothing new") && again.contains("No new requests"),
        "{again}"
    );
}

#[test]
fn a_script_gives_its_value_or_says_why_not() {
    let Some(fixture) = Fixture::open(&[("index.html", "<title>Script</title>")]) else {
        return;
    };
    fixture.act(json!([{"action": "navigate", "url": HOME}]));
    for (script, wanted) in [
        ("document.title", "\nScript\n"),
        ("({a: [1, null]})", "{\"a\":[1,null]}"),
        ("const n = await Promise.resolve(2); n + 1", "\n3\n"),
        ("const n = 5; n", "\n5\n"),
        ("Promise.resolve({b: 1}).then(x => x)", "{\"b\":1}"),
        ("(async () => 'later')()", "\nlater\n"),
        ("(async () => { throw new Error('no') })()", "Error: no"),
        ("document.body", "\nbody\n"),
        ("undefined", "\nundefined\n"),
        ("null", "\nnull\n"),
        ("NaN", "\nNaN\n"),
        ("nothing.here", "ReferenceError: nothing is not defined"),
        ("throw 'text'", "The script failed: \"text\""),
        ("let x = ;", "SyntaxError"),
    ] {
        let read = fixture.act(json!([{"action": "javascript_exec", "text": script}]));
        assert!(read.contains(wanted), "{script}: {read}");
    }
    let stopped = fixture.act(json!([{"action": "javascript_exec", "text": "for (;;) {}"}]));
    assert!(stopped.contains("ran too long"), "{stopped}");
    let after = fixture.act(json!([{"action": "javascript_exec", "text": "1 + 1"}]));
    assert!(after.contains("\n2\n"), "{after}");
}

/// Every way out that the prototype for ADR 27 found, tried by one page.
#[test]
fn a_page_reaches_no_server() {
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    tcp.set_nonblocking(true).unwrap();
    udp.set_nonblocking(true).unwrap();
    let host = tcp.local_addr().unwrap().to_string();
    let stun = udp.local_addr().unwrap().to_string();
    let page = format!(
        "<title>out</title><p id=done></p><iframe srcdoc='<img src=\"http://{host}/frame\">'></iframe>
<link rel=prefetch href='http://{host}/prefetch'><link rel=preconnect href='http://{host}'>
<style>@import 'http://{host}/css';</style><script>
const e = 'http://{host}', t = f => {{ try {{ f() }} catch {{}} }};
t(() => fetch(e, {{mode: 'no-cors'}}).catch(() => 0));
t(() => {{ new Image().src = e }});
t(() => navigator.sendBeacon(e, 'x'));
t(() => {{ new WebSocket('ws://{host}/') }});
t(() => {{ new EventSource(e) }});
t(() => {{ new Worker('/worker.js') }});
t(() => {{ new SharedWorker('/worker.js') }});
t(() => navigator.serviceWorker.register('/worker.js').catch(() => 0));
t(() => {{ new Worker(URL.createObjectURL(new Blob([`fetch('${{e}}', {{mode: 'no-cors'}}).catch(() => 0)`]))) }});
t(() => {{ const r = new RTCPeerConnection({{iceServers: [{{urls: 'stun:{stun}'}}]}}); r.createDataChannel('x'); r.createOffer().then(o => r.setLocalDescription(o)) }});
t(() => {{ const w = window.open(e); setTimeout(() => w?.close(), 500) }});
setTimeout(() => {{ done.textContent = 'all tried' }}, 1500);
</script>"
    );
    let worker = format!(
        "fetch('http://{host}/worker', {{mode: 'no-cors'}}).catch(() => 0); try {{ new WebSocket('ws://{host}/') }} catch {{}}"
    );
    let Some(fixture) = Fixture::open(&[("index.html", &page), ("worker.js", &worker)]) else {
        return;
    };
    let tried = fixture.act(json!([
        {"action": "navigate", "url": HOME, "tab_id": 1},
        {"action": "wait", "duration": 3},
        {"action": "read_page", "tab_id": 1}
    ]));
    assert!(tried.contains("all tried"), "{tried}");
    assert!(
        tried.contains("Refused, since pages have no network: http://")
            && tried.contains(&format!("http://{host}/worker"))
            && !tried.contains("chrome-extension"),
        "{tried}"
    );
    let blocked = |err: std::io::Error| err.kind() == std::io::ErrorKind::WouldBlock;
    assert!(tcp.accept().is_err_and(blocked), "a connection got out");
    assert!(
        udp.recv_from(&mut [0; 64]).is_err_and(blocked),
        "a packet got out"
    );
    // The listeners do notice one.
    std::net::TcpStream::connect(&host).unwrap();
    tcp.set_nonblocking(false).unwrap();
    tcp.accept().unwrap();
}

#[test]
fn chrome_starts_again_after_it_ended_and_leaves_no_profile() {
    let Some(fixture) = Fixture::open(&[("index.html", "<title>Home</title>")]) else {
        return;
    };
    let open = json!([{"action": "navigate", "url": HOME}]);
    assert!(fixture.act(open.clone()).contains("titled \"Home\""));
    let profiles = || {
        std::fs::read_dir(fixture.workspace.path().join("run/socium"))
            .unwrap()
            .count()
    };
    assert_eq!(profiles(), 1);
    *fixture.browser.work.running.lock().unwrap() = None;
    assert_eq!(profiles(), 0);
    let again = fixture.act(open);
    assert!(again.contains("titled \"Home\""), "{again}");
}
