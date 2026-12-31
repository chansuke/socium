//! Using the Chrome the user already runs, with their logins (ADR 27). All
//! of it is within reach of the connection, so whatever Socium sets here is
//! set for its own tabs only, and the user's are let go without a look.
use super::{AttachedOpen, Running, START_PATIENCE, VIEWPORT, World, auto_attach_pages};
use crate::chrome::{Attached, Connection};
use crate::control::TaskControl;
use crate::tool_error::ToolError;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// How long the user may take to answer Chrome's question.
const ALLOW_PATIENCE: Duration = Duration::from_secs(120);

/// Types of text that Chrome saves instead of showing.
const SAVED_TEXT: &[&str] = &["text/csv", "text/calendar", "text/vcard", "text/x-vcard"];

/// Connects to the Chrome that uses one of `data_dirs` and opens a tab.
pub(super) fn attach(
    world: &Arc<World>,
    data_dirs: &[PathBuf],
    control: &TaskControl,
) -> Result<Running, ToolError> {
    let this_start = {
        let mut state = world.lock();
        // The tabs that are there already are the user's.
        state.expects_tab = false;
        state.attached_mode = true;
        state.starts
    };
    let hearing = world.clone();
    let attached = Attached::open(
        data_dirs,
        ALLOW_PATIENCE,
        &|| control.is_cancelled(),
        move |connection, event| {
            hearing.hear(connection, &event, this_start);
        },
    )
    .map_err(|err| err.to_string())?;
    // Chrome reports the tabs that are there before it answers this.
    attached
        .connection()
        .call(
            None,
            "Target.setAutoAttach",
            auto_attach_pages(),
            START_PATIENCE,
            &|| control.is_cancelled(),
        )
        .map_err(|err| err.to_string())?;
    open_tab(world, attached.connection(), control)?;
    Ok(Running::Attached(attached))
}

/// Opens a tab in a window of its own, so none of the user's changes, and
/// asks Chrome not to bring it to the front.
pub(super) fn open_tab(
    world: &World,
    connection: &Connection,
    control: &TaskControl,
) -> Result<(), ToolError> {
    open_tab_with_patience(world, connection, control, START_PATIENCE)
}

fn open_tab_with_patience(
    world: &World,
    connection: &Connection,
    control: &TaskControl,
    patience: Duration,
) -> Result<(), ToolError> {
    let starts = {
        let mut state = world.lock();
        if !state.attached_mode || state.attached_open.is_some() {
            return Err("Cannot start another attached tab open".into());
        }
        state.attached_open = Some(AttachedOpen::default());
        state.starts
    };
    // Keep the listener running while waiting for the command response.
    let target: Result<String, ToolError> = (|| {
        let made = connection
            .call(None, "Target.createTarget", new_window(), patience, &|| {
                control.is_cancelled()
            })
            .map_err(|err| err.to_string())?;
        let target = made["targetId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or("Chrome returned no targetId")?;
        Ok(target.to_string())
    })();
    match target {
        Ok(target) => world.complete_attached_open(connection, starts, &target, patience, control),
        Err(err) => {
            world.abort_attached_open(connection, starts);
            Err(err)
        }
    }
}

fn new_window() -> Value {
    let (width, height) = VIEWPORT;
    json!({
        "url": "about:blank",
        "newWindow": true,
        "background": true,
        "width": width,
        // Below Chrome's bars and its banner about the connection.
        "height": height + 160,
    })
}

/// Whether Chrome would save the answer to a request for a document, given
/// what `Fetch.requestPaused` says about it, instead of showing it.
pub(super) fn is_download(paused: &Value) -> bool {
    let is_success = paused["responseStatusCode"]
        .as_u64()
        .is_some_and(|status| (200..300).contains(&status));
    if !is_success {
        return false;
    }
    // A link with a `download` attribute asks for no kind of page.
    let asks_for_a_page = paused["request"]["headers"]
        .as_object()
        .is_some_and(|headers| {
            headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("accept")
                    && value
                        .as_str()
                        .is_some_and(|kinds| kinds.contains("text/html"))
            })
        });
    if !asks_for_a_page {
        return true;
    }
    let header = |wanted: &str| {
        paused["responseHeaders"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|header| {
                header["name"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(wanted))
            })
            .and_then(|header| header["value"].as_str())
            .map(|value| {
                let first = value.split(';').next().unwrap_or_default();
                first.trim().to_ascii_lowercase()
            })
    };
    if header("content-disposition").is_some_and(|kind| !kind.is_empty() && kind != "inline") {
        return true;
    }
    // Without a type Chrome looks at the content.
    header("content-type").is_some_and(|kind| !kind.is_empty() && !is_shown(&kind))
}

fn is_shown(kind: &str) -> bool {
    if SAVED_TEXT.contains(&kind) {
        return false;
    }
    [
        "text/",
        "image/",
        "audio/",
        "video/",
        "multipart/x-mixed-replace",
    ]
    .iter()
    .any(|start| kind.starts_with(start))
        || ["+xml", "+json"].iter().any(|end| kind.ends_with(end))
        || matches!(
            kind,
            "application/json" | "application/javascript" | "application/xml" | "application/pdf"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    // A deterministic CDP peer: every attach is processed by World::hear
    // before the next step. No running Chrome or scheduling race is required.
    fn ownership_trace(
        steps: &[&'static str],
        expected: &[&str],
        detached: &[&str],
        succeeds: bool,
    ) {
        use crate::settings::BrowserSettings;
        use std::net::{TcpListener, TcpStream};
        use std::sync::mpsc::channel;
        use tungstenite::{Message, WebSocket};

        fn read(socket: &mut WebSocket<TcpStream>) -> Value {
            let Message::Text(text) = socket.read().unwrap() else {
                panic!("expected a CDP command");
            };
            serde_json::from_str(&text).unwrap()
        }

        fn send(socket: &mut WebSocket<TcpStream>, message: Value) {
            socket.send(Message::text(message.to_string())).unwrap();
        }

        let patience = Duration::from_secs(10);
        let world = Arc::new(World {
            sites: Some(super::super::Sites::new(&BrowserSettings::default())),
            ..World::default()
        });
        world.lock().attached_mode = true;
        let control = TaskControl::default();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("DevToolsActivePort"),
            format!(
                "{}\n/devtools/browser/mock",
                listener.local_addr().unwrap().port()
            ),
        )
        .unwrap();

        let (heard, events) = channel();
        let (finished, trace_done) = channel();
        let observing = world.clone();
        let cancelling = control.clone();
        let open_patience = if steps.contains(&"timeout") {
            Duration::from_secs(2)
        } else {
            patience
        };
        let steps = steps.to_vec();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(patience)).unwrap();
            stream.set_write_timeout(Some(patience)).unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let create = read(&mut socket);
            assert_eq!(create["method"], "Target.createTarget");
            let id = create["id"].clone();
            let uncancelled = TaskControl::default();

            let mut replied = false;
            for step in steps {
                match step {
                    "reply" => {
                        send(
                            &mut socket,
                            json!({"id": id, "result": {"targetId": "own"}}),
                        );
                        replied = true;
                    }
                    "refuse" => send(
                        &mut socket,
                        json!({"id": id, "error": {"code": -32000, "message": "refused"}}),
                    ),
                    "malformed" => send(&mut socket, json!({"id": id, "result": {}})),
                    "confirmed" => {
                        assert!(observing.wait(patience, &uncancelled, |state| {
                            state
                                .attached_open
                                .as_ref()
                                .and_then(|open| open.target.as_deref())
                                == Some("own")
                        }));
                    }
                    "finished" | "timeout" => {
                        assert!(observing.wait(patience, &uncancelled, |state| {
                            state.attached_open.is_none()
                        }));
                    }
                    "cancel" => cancelling.cancel(),
                    "closed:user" | "closed:own" => {
                        let target = step.strip_prefix("closed:").unwrap();
                        send(
                            &mut socket,
                            json!({
                                "method": "Target.detachedFromTarget",
                                "params": {"sessionId": format!("s-{target}")}
                            }),
                        );
                        events.recv_timeout(patience).unwrap();
                    }
                    name => {
                        let name = name.strip_prefix("attach:").unwrap();
                        let (target, url) = if name == "own-empty" {
                            ("own", "")
                        } else {
                            (name, "about:blank")
                        };
                        send(
                            &mut socket,
                            json!({
                                "method": "Target.attachedToTarget",
                                "params": {
                                    "sessionId": format!("s-{target}"),
                                    "targetInfo": {"targetId": target, "type": "page", "url": url},
                                    "waitingForDebugger": true
                                }
                            }),
                        );
                        events.recv_timeout(patience).unwrap();
                        if !replied {
                            assert!(
                                observing.lock().tabs.is_empty(),
                                "page adopted before its command response"
                            );
                        }
                    }
                }
            }
            finished.send(()).unwrap();

            // The barrier is sent after open_tab and all events have finished,
            // so every earlier outgoing CDP command is observed.
            let mut commands = Vec::new();
            loop {
                let command = read(&mut socket);
                send(&mut socket, json!({"id": command["id"], "result": {}}));
                if command["method"] == "Browser.getVersion" {
                    break;
                }
                commands.push(command);
            }
            commands
        });

        let hearing = world.clone();
        let attached = Attached::open(
            &[dir.path().to_path_buf()],
            patience,
            &|| false,
            move |connection, event| {
                hearing.hear(connection, &event, 0);
                heard.send(()).unwrap();
            },
        )
        .unwrap();
        let result = open_tab_with_patience(&world, attached.connection(), &control, open_patience);
        assert_eq!(result.is_ok(), succeeds, "{result:?}");
        trace_done.recv_timeout(patience).unwrap();
        attached
            .connection()
            .call(None, "Browser.getVersion", json!({}), patience, &|| false)
            .unwrap();
        let commands = server.join().unwrap();

        let state = world.lock();
        assert!(state.attached_open.is_none());
        let tabs: Vec<_> = state.tabs.iter().map(|tab| tab.target.as_str()).collect();
        assert_eq!(tabs, expected);
        assert_eq!(state.owners.len(), expected.len());
        if let Some(last) = state.tabs.last() {
            assert_eq!(state.active, last.number);
        }
        for command in &commands {
            let method = command["method"].as_str().unwrap();
            let session = command["sessionId"].as_str().unwrap_or_default();
            match method {
                "Target.detachFromTarget" => {
                    let session = command["params"]["sessionId"].as_str().unwrap();
                    assert!(
                        detached
                            .iter()
                            .any(|target| session == format!("s-{target}")),
                        "unexpected detach: {command}"
                    );
                }
                "Runtime.runIfWaitingForDebugger" => {
                    assert!(
                        expected
                            .iter()
                            .chain(detached)
                            .any(|target| session == format!("s-{target}")),
                        "unexpected resume: {command}"
                    );
                }
                _ => {
                    // No setup on the user's session, even transiently.
                    assert!(
                        expected
                            .iter()
                            .any(|target| session == format!("s-{target}")),
                        "unowned session was configured: {command}"
                    );
                }
            }
        }
        for target in expected {
            let session = format!("s-{target}");
            let setups = commands
                .iter()
                .filter(|c| c["sessionId"] == session && c["method"] == "Fetch.enable")
                .count();
            assert_eq!(setups, 1);
            assert!(commands.iter().any(|c| {
                c["sessionId"] == session && c["method"] == "Runtime.runIfWaitingForDebugger"
            }));
        }
        for target in detached {
            let session = format!("s-{target}");
            let resume = commands
                .iter()
                .position(|c| {
                    c["sessionId"] == session && c["method"] == "Runtime.runIfWaitingForDebugger"
                })
                .expect("unowned tab not resumed");
            let detach = commands
                .iter()
                .position(|c| {
                    c["params"]["sessionId"] == session && c["method"] == "Target.detachFromTarget"
                })
                .expect("unowned tab not detached");
            assert!(resume < detach);
        }
    }

    #[test]
    fn attached_open_correlates_the_response_not_the_first_blank_page() {
        for order in [
            &["attach:user", "attach:own", "reply"][..],
            &["attach:own", "attach:user", "reply"][..],
            &["reply", "confirmed", "attach:user", "attach:own"][..],
            &["attach:user", "reply", "confirmed", "attach:own"][..],
            &["attach:user", "attach:own-empty", "reply"][..],
            &["attach:user", "attach:own", "attach:own", "reply"][..],
        ] {
            ownership_trace(order, &["own"], &["user"], true);
        }
        ownership_trace(
            &["attach:user", "attach:late", "attach:own", "reply"],
            &["own"],
            &["user", "late"],
            true,
        );
    }

    #[test]
    fn attached_open_releases_candidates_on_failed_or_cancelled_create() {
        for order in [
            &["attach:user", "refuse", "finished", "attach:late"][..],
            &["attach:user", "malformed", "finished", "attach:late"][..],
        ] {
            ownership_trace(order, &[], &["user", "late"], false);
        }
        for order in [
            &["attach:user", "cancel", "finished", "reply", "attach:own"][..],
            &["attach:user", "timeout", "reply", "attach:own"][..],
            &["reply", "confirmed", "timeout", "attach:own", "attach:user"][..],
        ] {
            ownership_trace(order, &[], &["user", "own"], false);
        }
    }

    #[test]
    fn attached_ownership_never_uses_the_isolated_bootstrap_heuristic() {
        let mut state = super::super::State {
            attached_mode: true,
            expects_tab: true,
            ..Default::default()
        };
        state.add_tab(1, "parent".into(), "parent-session".into());
        state.attached_open = Some(AttachedOpen::default());
        assert!(!state.is_own(&json!({"targetId": "user", "url": "about:blank"})));
        assert!(state.is_own(&json!({"targetId": "popup", "openerId": "parent"})));
        assert!(!state.is_own(&json!({"targetId": "other-popup", "openerId": "user"})));
        state.attached_open.as_mut().unwrap().target = Some("own".into());
        assert!(state.is_own(&json!({"targetId": "own", "url": ""})));
        assert!(!state.is_own(&json!({"targetId": "user", "url": "about:blank"})));
    }

    #[test]
    fn attached_open_drops_a_candidate_that_detached_before_the_reply() {
        ownership_trace(
            &["attach:user", "closed:user", "attach:own", "reply"],
            &["own"],
            &[],
            true,
        );
        ownership_trace(
            &["attach:own", "closed:own", "reply", "timeout"],
            &[],
            &[],
            false,
        );
    }

    #[test]
    fn what_chrome_would_save_is_told_from_what_it_shows() {
        let page = "text/html,application/xhtml+xml";
        let answer = |status: u64, accept: Option<&str>, headers: &[(&str, &str)]| {
            let headers: Vec<Value> = headers
                .iter()
                .map(|(name, value)| json!({"name": name, "value": value}))
                .collect();
            json!({
                "responseStatusCode": status,
                "responseHeaders": headers,
                "request": {"headers": accept.map_or(json!({}), |kinds| json!({"Accept": kinds}))},
            })
        };
        for (is_saved, status, accept, headers) in [
            (false, 200, Some(page), &[][..]),
            (
                false,
                200,
                Some(page),
                &[("Content-Type", "text/HTML; charset=utf-8")],
            ),
            (false, 200, Some(page), &[("content-type", "image/svg+xml")]),
            (
                false,
                200,
                Some(page),
                &[("Content-Type", "application/pdf")],
            ),
            (
                false,
                200,
                Some(page),
                &[("Content-Disposition", "inline; filename=a.pdf")],
            ),
            (false, 302, None, &[("Location", "/")]),
            (
                false,
                404,
                Some(page),
                &[("Content-Type", "application/zip")],
            ),
            (true, 200, None, &[("Content-Type", "text/html")]),
            (
                true,
                200,
                Some(page),
                &[("content-disposition", "Attachment; filename=\"a.html\"")],
            ),
            (
                true,
                200,
                Some(page),
                &[("Content-Type", "application/zip")],
            ),
            (true, 200, Some(page), &[("Content-Type", "text/csv")]),
        ] {
            assert_eq!(
                is_download(&answer(status, accept, headers)),
                is_saved,
                "{status} {accept:?} {headers:?}"
            );
        }
    }
}
