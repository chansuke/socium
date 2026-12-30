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
    let path = format!(
        "{}:/usr/bin:/opt/google/chrome",
        crate::host::process_env("PATH").unwrap_or_default()
    );
    let browser = BrowserControl::new(
        &BrowserSettings::default(),
        Path::new("/nonexistent"),
        &|name| match name {
            "PATH" => Some(path.clone()),
            "XDG_RUNTIME_DIR" => Some(runtime.display().to_string()),
            _ => None,
        },
    );
    assert!(
        browser.program.is_some() || crate::host::process_env("SOCIUM_REQUIRE_CHROME").is_none(),
        "Chrome is required but was not found"
    );
    browser.program.is_some().then_some(browser)
}

impl Fixture {
    /// `None` without a Chrome to test with.
    fn open(files: &[(&str, &str)]) -> Option<Self> {
        let workspace = tempfile::tempdir().unwrap();
        let browser = browser_for_tests(&workspace.path().join("run"))?;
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
                input: &input,
                control: &TaskControl::default(),
                images: sees.then_some(&images),
                sensitive: &self.sensitive,
            },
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
fn reference(page: &str, label: &str) -> Value {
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
    *fixture.browser.running.lock().unwrap() = None;
    assert_eq!(profiles(), 0);
    let again = fixture.act(open);
    assert!(again.contains("titled \"Home\""), "{again}");
}
