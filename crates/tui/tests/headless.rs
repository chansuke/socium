//! `socium -p` end to end: the real binary against a local server that
//! speaks the Anthropic streaming format. The environment is cleared, so no
//! provider key or user configuration is read, and nothing leaves the host.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests read the runner's PATH and stall the fake server on purpose"
)]
#![expect(
    clippy::unwrap_used,
    reason = "fixture helpers outside #[test] functions fail the test by panicking"
)]
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

/// What the fake server does with each request, in order.
enum Reply {
    Events(Vec<Value>),
    /// Accept the request and never answer.
    Stall,
}

fn text_reply(text: &str) -> Reply {
    Reply::Events(vec![
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 12}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}),
        json!({"type": "message_stop"}),
    ])
}

fn tool_reply(name: &str, input: Value) -> Reply {
    tool_call_reply("call-1", name, input)
}

fn tool_call_reply(id: &str, name: &str, input: Value) -> Reply {
    Reply::Events(vec![
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 12}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": input.to_string()}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ])
}

/// Serves `replies` on a loopback port and records each request body.
fn serve(replies: Vec<Reply>) -> (u16, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let recorded = bodies.clone();
    thread::spawn(move || {
        let mut held = Vec::new();
        for reply in replies {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let body = read_request(&stream);
            recorded.lock().unwrap().push(body);
            match reply {
                Reply::Stall => held.push(stream),
                Reply::Events(events) => {
                    let mut stream = stream;
                    let mut response = String::from(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
                    );
                    for event in events {
                        response.push_str(&format!("data: {event}\n\n"));
                    }
                    let _ = stream.write_all(response.as_bytes());
                }
            }
        }
        // Keep stalled connections open until the client gives up.
        thread::sleep(std::time::Duration::from_secs(30));
        drop(held);
    });
    (port, bodies)
}

fn read_request(stream: &TcpStream) -> Value {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

struct Fixture {
    root: tempfile::TempDir,
    workspace: std::path::PathBuf,
}

fn fixture(port: u16) -> Fixture {
    fixture_with_models(port, "")
}

/// `extra` is appended to models.toml, such as more `[[models]]`.
fn fixture_with_models(port: u16, extra: &str) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(root.path().join("home")).unwrap();
    std::fs::write(
        root.path().join("models.toml"),
        format!(
            "default = \"local\"\n[providers.local]\nwire = \"anthropic\"\nbase_url = \"http://127.0.0.1:{port}\"\napi_key_env = \"LOCAL_KEY\"\n[[models]]\nalias = \"local\"\nprovider = \"local\"\nid = \"local-model\"\n{extra}"
        ),
    )
    .unwrap();
    Fixture { root, workspace }
}

fn command(fixture: &Fixture, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_socium"));
    command
        .args(args)
        .current_dir(&fixture.workspace)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", fixture.root.path().join("home"))
        .env("LOCAL_KEY", "test-key")
        .env(
            "SOCIUM_MODELS_FILE",
            fixture.root.path().join("models.toml"),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The HTTP client needs CA certificates even for a loopback server; a
    // build sandbox has them only through these variables.
    for name in ["SSL_CERT_FILE", "NIX_SSL_CERT_FILE"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

/// Every line of stdout as JSON; the test fails on anything else.
fn records(output: &Output) -> Vec<Value> {
    String::from_utf8(output.stdout.clone())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap_or_else(|e| panic!("{e}: {line}")))
        .collect()
}

fn of_type<'a>(records: &'a [Value], kind: &str) -> Vec<&'a Value> {
    records.iter().filter(|r| r["type"] == kind).collect()
}

#[test]
fn a_turn_prints_only_versioned_json_lines_and_its_result() {
    let (port, bodies) = serve(vec![text_reply("hello from the fake model")]);
    let fixture = fixture(port);
    let output = command(
        &fixture,
        &["-p", "say hello", "--output-format", "stream-json"],
    )
    .output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    let records = records(&output);
    assert!(records.iter().all(|r| r["v"] == 1), "{records:#?}");
    assert_eq!(records[0]["type"], "started");
    assert_eq!(records[0]["model"], "local");
    assert!(!of_type(&records, "activity").is_empty());
    let finished = records.last().unwrap();
    assert_eq!(finished["type"], "finished");
    assert_eq!(finished["ok"], true);
    assert_eq!(finished["text"], "hello from the fake model");
    assert_eq!(finished["usage"]["input_tokens"], 12);
    assert_eq!(finished["session"], records[0]["session"]);
    assert_eq!(
        bodies.lock().unwrap()[0]["messages"][0]["content"],
        "say hello"
    );
    assert!(!stderr.contains("\"v\""), "{stderr}");
}

#[test]
fn a_call_that_needs_approval_is_refused_and_the_model_is_told_why() {
    let (port, bodies) = serve(vec![
        tool_reply("run_command", json!({"command": ["touch", "created"]})),
        text_reply("understood"),
    ]);
    let fixture = fixture(port);
    let output = command(
        &fixture,
        &["-p", "make a file", "--output-format", "stream-json"],
    )
    .output()
    .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!fixture.workspace.join("created").exists());
    let bodies = bodies.lock().unwrap();
    let result = bodies[1]["messages"][2]["content"][0].clone();
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["is_error"], true);
    assert!(
        result["content"].as_str().unwrap().contains("config.toml"),
        "{result}"
    );
    let records = records(&output);
    assert!(
        of_type(&records, "activity")
            .iter()
            .any(|r| r["event"]["type"] == "tool_finished" && r["event"]["is_error"] == true),
        "{records:#?}"
    );
}

#[test]
fn skipping_permissions_runs_a_call_that_would_need_approval() {
    let (port, bodies) = serve(vec![
        tool_reply(
            "str_replace_based_edit_tool",
            json!({"command": "create", "path": "build.rs", "file_text": "fn main() {}\n"}),
        ),
        text_reply("done"),
        text_reply("done"),
    ]);
    let fixture = fixture(port);
    let output = command(
        &fixture,
        &["-p", "add a build script", "--dangerously-skip-permissions"],
    )
    .output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("--dangerously-skip-permissions"),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("build.rs")).unwrap(),
        "fn main() {}\n"
    );
    let result = bodies.lock().unwrap()[1]["messages"][2]["content"][0].clone();
    assert_eq!(result["type"], "tool_result");
    assert_ne!(result["is_error"], true, "{result}");
}

#[test]
fn an_interrupt_cancels_the_turn_and_still_reports_it() {
    let (port, _) = serve(vec![Reply::Stall]);
    let fixture = fixture(port);
    let mut child = command(&fixture, &["--output-format", "stream-json", "-p", "wait"])
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    stdout.read_line(&mut first).unwrap();
    assert!(first.contains("\"started\""), "{first}");
    thread::sleep(std::time::Duration::from_millis(500));
    let killed = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(130));
    let finished: Value = serde_json::from_str(rest.lines().last().unwrap()).unwrap();
    assert_eq!(finished["type"], "finished");
    assert_eq!(finished["ok"], false);
    assert!(
        finished["error"].as_str().unwrap().contains("cancelled"),
        "{finished}"
    );
}

#[test]
fn a_plan_the_model_records_reaches_the_activity_lines_and_the_result() {
    let (port, bodies) = serve(vec![
        tool_reply(
            "update_plan",
            json!({"goal": "Fix the parser", "tasks": [
                {"id": "repro", "title": "Reproduce", "status": "done"},
                {"id": "fix", "title": "Fix it", "status": "active"}
            ]}),
        ),
        text_reply("planned"),
    ]);
    let fixture = fixture(port);
    let output = command(
        &fixture,
        &["-p", "fix the parser", "--output-format", "stream-json"],
    )
    .output()
    .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bodies = bodies.lock().unwrap();
    assert!(
        bodies[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "update_plan")
    );
    let receipt = bodies[1]["messages"][2]["content"][0]["content"]
        .as_str()
        .unwrap();
    assert!(
        receipt.starts_with("Plan r1 \"Fix the parser\": 50% (1 of 2 tasks done), 1 active"),
        "{receipt}"
    );
    let records = records(&output);
    let updated = of_type(&records, "activity")
        .into_iter()
        .find(|r| r["event"]["type"] == "plan_updated")
        .unwrap_or_else(|| panic!("{records:#?}"));
    assert_eq!(updated["event"]["plan"]["goal"], "Fix the parser");
    let finished = records.last().unwrap();
    assert_eq!(finished["plan"], updated["event"]["plan"]);
}

/// Runs the binary with `stdin` piped in instead of an empty input.
fn with_stdin(mut command: Command, stdin: &str) -> Output {
    let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn by_default_stdout_holds_only_the_reply_text() {
    let (port, _) = serve(vec![text_reply("hello from the fake model")]);
    let fixture = fixture(port);
    let output = command(&fixture, &["-p", "say hello"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "hello from the fake model\n"
    );
    assert!(!stderr.contains("\"v\""), "{stderr}");
}

#[test]
fn terminal_control_characters_in_the_reply_are_not_printed() {
    // OSC 52 would write to the clipboard of the terminal that shows it.
    let reply = "a\u{1b}]52;c;ZXZpbA==\u{7}b\tc\u{9b}31md\r\ne";
    let (port, _) = serve(vec![text_reply(reply)]);
    let fixture = fixture(port);
    let output = command(&fixture, &["-p", "say hello"]).output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "a]52;c;ZXZpbA==b\tc31md\ne\n"
    );
}

#[test]
fn piped_stdin_comes_before_the_prompt_after_a_blank_line() {
    let (port, bodies) = serve(vec![text_reply("summary")]);
    let fixture = fixture(port);
    let output = with_stdin(
        command(&fixture, &["summarize this", "-p"]),
        "line one\nline two\n",
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        bodies.lock().unwrap()[0]["messages"][0]["content"],
        "line one\nline two\n\nsummarize this"
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "summary\n");
}

#[test]
fn piped_stdin_alone_is_the_prompt() {
    let (port, bodies) = serve(vec![text_reply("hi")]);
    let fixture = fixture(port);
    let output = with_stdin(command(&fixture, &["-p"]), "say hi\n");
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        bodies.lock().unwrap()[0]["messages"][0]["content"],
        "say hi"
    );
}

#[test]
fn stdin_that_stays_open_without_data_is_skipped_with_a_warning() {
    // An agent's shell or a CI runner can hand over a socket or pipe that
    // never closes; the turn must not wait for its end.
    let (port, bodies) = serve(vec![text_reply("done")]);
    let fixture = fixture(port);
    let mut child = command(&fixture, &["-p", "say done"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let open_stdin = child.stdin.take();
    let pid = child.id();
    let (sender, receiver) = std::sync::mpsc::channel();
    thread::spawn(move || sender.send(child.wait_with_output().unwrap()));
    let output = receiver
        .recv_timeout(std::time::Duration::from_secs(30))
        .unwrap_or_else(|_| {
            let _ = Command::new("kill").arg(pid.to_string()).status();
            panic!("socium -p kept waiting for stdin to close");
        });
    drop(open_stdin);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "done\n");
    assert_eq!(
        bodies.lock().unwrap()[0]["messages"][0]["content"],
        "say done"
    );
    assert!(stderr.contains("< /dev/null"), "{stderr}");
}

#[test]
fn stdin_is_read_to_its_end_once_its_first_bytes_arrive() {
    // The wait covers only silence before any input: a writer that pauses
    // longer than it between chunks still has all of its text read.
    let (port, bodies) = serve(vec![text_reply("ok")]);
    let fixture = fixture(port);
    let mut child = command(&fixture, &["-p"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"first part").unwrap();
    stdin.flush().unwrap();
    thread::sleep(std::time::Duration::from_secs(4));
    stdin.write_all(b", second part\n").unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(
        bodies.lock().unwrap()[0]["messages"][0]["content"],
        "first part, second part"
    );
    assert!(!stderr.contains("/dev/null"), "{stderr}");
}

#[test]
fn no_prompt_and_empty_stdin_is_a_usage_error() {
    let fixture = fixture(1);
    let output = command(&fixture, &["-p"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("the prompt is empty"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn json_output_is_the_finished_record_alone() {
    let (port, _) = serve(vec![text_reply("hello")]);
    let fixture = fixture(port);
    let output = command(&fixture, &["-p", "say hello", "--output-format=json"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let records = records(&output);
    assert_eq!(records.len(), 1, "{records:#?}");
    assert_eq!(records[0]["v"], 1);
    assert_eq!(records[0]["type"], "finished");
    assert_eq!(records[0]["ok"], true);
    assert_eq!(records[0]["text"], "hello");
}

#[test]
fn a_failed_turn_in_text_mode_reports_the_error_on_stderr() {
    let (port, _) = serve(vec![Reply::Events(vec![json!({
        "type": "error",
        "error": {"type": "invalid_request_error", "message": "the fake model refuses"}
    })])]);
    let fixture = fixture(port);
    let output = command(&fixture, &["-p", "say hello"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        output.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("socium: ") && line.contains("the fake model refuses")),
        "{stderr}"
    );
}

/// The directory of `program` on the test's PATH, resolved to the store
/// path the sandbox accepts.
fn program_on_path(program: &str) -> std::path::PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("{program} is not on PATH"))
        .canonicalize()
        .unwrap()
}

#[test]
fn a_missing_ripgrep_is_named_at_startup() {
    let (port, _) = serve(vec![text_reply("hi")]);
    let fixture = fixture(port);
    let bin = fixture.root.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // Only bwrap, git, and the `true` the sandbox check runs, from their
    // own directories; no rg. A build sandbox may have no /usr/bin to fall
    // back on.
    let dirs = ["bwrap", "git", "true"]
        .map(|program| program_on_path(program).parent().unwrap().to_path_buf());
    let output = command(&fixture, &["-p", "hi"])
        .env("PATH", std::env::join_paths(dirs).unwrap())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    // The sandbox also looks in /usr/bin and /bin, whatever PATH says, so
    // a host that installed rg there still finds it.
    let in_system = ["/usr/bin/rg", "/bin/rg"]
        .iter()
        .any(|path| std::path::Path::new(path).exists());
    assert_eq!(
        stderr.contains("ripgrep (rg) is not installed"),
        !in_system,
        "{stderr}"
    );
    assert!(!stderr.contains("git is not installed"), "{stderr}");
}

#[test]
fn version_prints_the_package_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_socium"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("socium {}\n", env!("CARGO_PKG_VERSION"))
    );
}

/// `socium --client-bridge` with JSON Lines on its stdin and stdout.
struct Bridge {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    records: std::sync::mpsc::Receiver<Value>,
    reader: Option<thread::JoinHandle<()>>,
}

impl Bridge {
    fn start(fixture: &Fixture) -> Self {
        let mut child = command(fixture, &["--client-bridge"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (send, records) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || {
            for line in stdout.lines() {
                let record: Value = serde_json::from_str(&line.unwrap()).unwrap();
                if send.send(record).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            records,
            reader: Some(reader),
        }
    }

    fn send(&mut self, request: Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{request}").unwrap();
    }

    /// Every record up to and including the next one of type `kind`.
    fn until(&self, kind: &str) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let record = self
                .records
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap_or_else(|error| panic!("waiting for {kind} after {seen:#?}: {error}"));
            let done = record["type"] == kind;
            seen.push(record);
            if done {
                break seen;
            }
        }
    }

    fn next(&self, kind: &str) -> Value {
        self.until(kind).pop().unwrap()
    }

    /// Sends a request and returns the error of its response.
    fn request(&mut self, request: Value) -> Value {
        let id = request["id"].clone();
        self.send(request);
        let response = self.next("response");
        assert_eq!(response["id"], id);
        response["error"].clone()
    }

    /// Closes stdin and expects a clean exit.
    fn finish(mut self) {
        drop(self.stdin.take());
        assert!(self.child.wait().unwrap().success());
        self.reader.take().unwrap().join().unwrap();
    }
}

#[test]
fn client_bridge_keeps_approval_and_persisted_conversations_in_core() {
    let (port, _) = serve(vec![
        tool_reply("run_command", json!({"command": ["touch", "created"]})),
        text_reply("Done."),
    ]);
    let fixture = fixture(port);
    let mut bridge = Bridge::start(&fixture);
    let initial = bridge.next("session");
    let session = initial["session"].as_str().unwrap();
    bridge.send(json!({"id": "turn-1", "action": "prompt", "text": "Create a file."}));
    assert_eq!(bridge.next("running")["turn"], "turn-1");
    let approval = bridge.next("approval");
    assert_eq!(approval["tool"], "run_command");
    assert!(!fixture.workspace.join("created").exists());
    let error = bridge.request(json!({
        "id": "answer", "action": "approve", "request": approval["request"], "allow": true,
    }));
    assert_eq!(error, Value::Null);
    assert_eq!(bridge.next("delta")["text"], "Done.");
    let finished = bridge.next("session");
    assert_eq!(finished["session"], session);
    assert!(fixture.workspace.join("created").is_file());
    assert_eq!(
        finished["messages"].as_array().unwrap().last().unwrap()["text"],
        "Done."
    );

    bridge.send(json!({"id": "fresh", "action": "new"}));
    let fresh = bridge.next("session");
    assert_ne!(fresh["session"], session);
    assert_eq!(fresh["sessions"][0]["id"], session);
    bridge.send(json!({"id": "reopen", "action": "resume", "session": session}));
    let resumed = bridge.next("session");
    assert_eq!(resumed["session"], session);
    assert_eq!(resumed["messages"], finished["messages"]);
    bridge.finish();
}

#[test]
fn client_bridge_sends_pictures_of_the_session_also_while_a_turn_waits() {
    let (port, _) = serve(vec![
        tool_reply("run_command", json!({"command": ["touch", "created"]})),
        text_reply("Done."),
    ]);
    let fixture = fixture(port);
    let mut bridge = Bridge::start(&fixture);
    let initial = bridge.next("session");
    let images = fixture
        .workspace
        .join(".socium/sessions")
        .join(initial["session"].as_str().unwrap())
        .join("images");
    std::fs::create_dir_all(&images).unwrap();
    // The smallest PNG: its signature is what tells the format.
    std::fs::write(images.join("0a.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    std::fs::write(images.join("../secret.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let ask = |bridge: &mut Bridge, file: &str| {
        bridge.send(json!({"id": file, "action": "image", "file": file}));
        let picture = bridge.next("image");
        assert_eq!(picture["id"], file);
        picture
    };
    assert_eq!(ask(&mut bridge, "0a.png")["data"], "iVBORw0KGgo=");

    bridge.send(json!({"id": "turn-1", "action": "prompt", "text": "Create a file."}));
    let approval = bridge.next("approval");
    assert_eq!(approval["image"], Value::Null);
    assert_eq!(ask(&mut bridge, "0a.png")["mediaType"], "image/png");
    for file in ["gone.png", "../secret.png"] {
        assert_eq!(ask(&mut bridge, file)["data"], Value::Null, "{file}");
    }
    let error = bridge.request(json!({
        "id": "answer", "action": "approve", "request": approval["request"], "allow": false,
    }));
    assert_eq!(error, Value::Null);
    bridge.next("session");
    bridge.finish();
}

#[test]
fn client_bridge_switches_models_only_between_turns() {
    let (port, bodies) = serve(vec![Reply::Stall]);
    let fixture = fixture_with_models(
        port,
        "[[models]]\nalias = \"spare\"\nprovider = \"local\"\nid = \"spare-model\"\ndescription = \"Second model\"\n",
    );
    let mut bridge = Bridge::start(&fixture);
    let initial = bridge.next("session");
    assert_eq!(initial["model"], "local");
    let models = initial["models"].as_array().unwrap();
    let model = |alias: &str| {
        models
            .iter()
            .find(|m| m["alias"] == alias)
            .unwrap_or_else(|| panic!("{alias} in {models:#?}"))
    };
    assert_eq!(model("spare")["description"], "Second model");
    assert_eq!(model("spare")["unavailable"], Value::Null);
    // Built-in models need a key this environment does not have.
    assert!(model("opus")["unavailable"].is_string());

    assert_ne!(
        bridge.request(json!({"id": "unknown", "action": "set_model", "model": "missing"})),
        Value::Null
    );
    bridge.send(json!({"id": "switch", "action": "set_model", "model": "spare"}));
    let switched = bridge.until("response");
    let session = switched
        .iter()
        .find(|r| r["type"] == "session")
        .unwrap_or_else(|| panic!("{switched:#?}"));
    assert_eq!(session["model"], "spare");
    assert_eq!(switched.last().unwrap()["error"], Value::Null);

    assert_eq!(
        bridge.request(json!({"id": "turn-1", "action": "prompt", "text": "Hello."})),
        Value::Null
    );
    // The turn holds the stalled request open until it is stopped.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while bodies.lock().unwrap().is_empty() {
        assert!(std::time::Instant::now() < deadline, "no model request");
        thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(bodies.lock().unwrap()[0]["model"], "spare-model");
    let error = bridge.request(json!({"id": "busy", "action": "set_model", "model": "local"}));
    assert_eq!(error, "Finish or stop the current turn first.");
    assert_eq!(
        bridge.request(json!({"id": "stop", "action": "cancel"})),
        Value::Null
    );
    assert_eq!(bridge.next("session")["model"], "spare");
    bridge.finish();
}

#[test]
fn client_bridge_allows_what_a_request_offers_for_the_session() {
    let touch = json!({"command": ["touch", "created"]});
    let (port, _) = serve(vec![
        tool_call_reply("call-1", "run_command", touch.clone()),
        tool_call_reply("call-2", "run_command", touch),
        text_reply("Done."),
    ]);
    let fixture = fixture(port);
    let mut bridge = Bridge::start(&fixture);
    bridge.next("session");
    bridge.send(json!({"id": "turn-1", "action": "prompt", "text": "Touch twice."}));
    let approval = bridge.next("approval");
    let offered = approval["sessionOption"].as_str().unwrap();
    assert!(offered.contains("touch created"), "{offered}");
    let error = bridge.request(json!({
        "id": "answer", "action": "approve", "request": approval["request"],
        "allow": true, "scope": "session",
    }));
    assert_eq!(error, Value::Null);
    let rest = bridge.until("session");
    assert_eq!(of_type(&rest, "approval"), Vec::<&Value>::new());
    let commands = rest
        .iter()
        .filter(|r| r["type"] == "activity" && r["phase"] == "command")
        .count();
    assert_eq!(commands, 2, "{rest:#?}");
    assert_eq!(
        rest.last().unwrap()["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["text"],
        "Done."
    );
    bridge.finish();
}

#[test]
fn client_bridge_activity_names_the_program_but_not_its_arguments() {
    let secret = "sk-live-activity-secret";
    let plain = json!({"command": ["/usr/bin/touch", format!("--token={secret}")]});
    // Shown as `"run sk-live-…"`, which reads as one quoted program name.
    let quoted = json!({"command": ["\"run", format!("{secret}\"")]});
    let (port, _) = serve(vec![
        tool_call_reply("call-1", "run_command", plain),
        tool_call_reply("call-2", "run_command", quoted),
        text_reply("Done."),
    ]);
    let fixture = fixture(port);
    let mut bridge = Bridge::start(&fixture);
    bridge.next("session");
    bridge.send(json!({"id": "turn-1", "action": "prompt", "text": "Run both."}));
    let mut records = Vec::new();
    for answer in ["answer-1", "answer-2"] {
        records.extend(bridge.until("approval"));
        let approval = records.last().unwrap().clone();
        bridge.send(json!({
            "id": answer, "action": "approve", "request": approval["request"], "allow": true,
        }));
        // Kept: the command may start before the answer's response arrives.
        records.extend(bridge.until("response"));
        assert_eq!(records.last().unwrap()["error"], Value::Null);
    }
    records.extend(bridge.until("session"));
    let activity = of_type(&records, "activity");
    let details = activity
        .iter()
        .filter(|r| r["phase"] == "command")
        .map(|r| r["detail"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        details,
        vec![json!("touch"), json!("\"run")],
        "{records:#?}"
    );
    for record in activity {
        assert!(!record.to_string().contains(secret), "{record}");
    }
    bridge.finish();
}

#[test]
fn client_bridge_streams_the_plan_and_what_the_agent_is_doing() {
    let (port, _) = serve(vec![
        tool_reply(
            "update_plan",
            json!({"goal": "Fix the parser", "tasks": [
                {"id": "repro", "title": "Reproduce", "status": "done"},
                {"id": "fix", "title": "Fix it", "status": "active"}
            ]}),
        ),
        text_reply("planned"),
    ]);
    let fixture = fixture(port);
    let mut bridge = Bridge::start(&fixture);
    assert_eq!(bridge.next("session")["plan"], Value::Null);
    bridge.send(json!({"id": "turn-1", "action": "prompt", "text": "Fix the parser."}));
    let records = bridge.until("session");
    let plan = &of_type(&records, "plan")
        .first()
        .unwrap_or_else(|| panic!("{records:#?}"))["plan"];
    assert_eq!(plan["goal"], "Fix the parser");
    assert_eq!(plan["done"], 500);
    assert_eq!(plan["tasks"][1]["id"], "fix");
    assert_eq!(plan["tasks"][1]["status"], "active");
    assert_eq!(records.last().unwrap()["plan"], *plan);
    let phases = of_type(&records, "activity")
        .into_iter()
        .map(|r| (r["phase"].as_str().unwrap(), r["detail"].as_str()))
        .collect::<Vec<_>>();
    assert_eq!(phases.first(), Some(&("requesting", Some("local"))));
    assert!(
        phases.contains(&("tool", Some("update_plan"))),
        "{phases:?}"
    );
    assert_eq!(phases.last(), Some(&("responding", None)));
    // Repeated progress of the same kind is one activity line.
    assert!(
        phases.windows(2).all(|pair| pair[0] != pair[1]),
        "{phases:?}"
    );
    bridge.finish();
}
