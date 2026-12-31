//! A Chrome that Socium drives with the Chrome DevTools Protocol (ADR 27):
//! one it starts, over a pipe, or the user's own, over a WebSocket. This
//! module knows how to reach one, call a method and hear events; what the
//! model may do with it is decided above.
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead as _, BufReader, PipeReader, PipeWriter, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

mod attached;
pub(crate) use attached::Attached;

/// The descriptors `--remote-debugging-pipe` reads commands from and writes
/// messages to.
const COMMANDS_FD: i32 = 3;
const MESSAGES_FD: i32 = 4;
/// How often a wait looks for a cancellation.
const TICK: Duration = Duration::from_millis(50);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum ChromeError {
    #[error("Chrome could not be started: {0}")]
    Start(String),
    #[error("The user's Chrome could not be used: {0}")]
    Attach(String),
    #[error("Chrome has ended")]
    Ended,
    #[error("Chrome did not answer {0} in time")]
    Timeout(String),
    #[error("Cancelled")]
    Cancelled,
    /// Chrome refused the call; the text is its reason.
    #[error("{0}")]
    Refused(String),
}

/// Something Chrome reports by itself.
pub(crate) struct Event<'a> {
    pub(crate) method: &'a str,
    pub(crate) params: &'a Value,
    /// The page or frame it comes from.
    pub(crate) session: Option<&'a str>,
}

/// Sends commands to one Chrome. Clones share the connection.
#[derive(Clone)]
pub(crate) struct Connection(Arc<Shared>);

struct Shared {
    writer: Mutex<Wire>,
    pending: Mutex<Pending>,
}

/// How messages go to Chrome.
enum Wire {
    /// Each ends with a zero byte.
    Pipe(PipeWriter),
    Socket(Box<tungstenite::WebSocket<std::net::TcpStream>>),
}

impl Wire {
    /// `false` when Chrome is gone.
    fn send(&mut self, message: String) -> bool {
        match self {
            Self::Pipe(pipe) => {
                let mut bytes = message.into_bytes();
                bytes.push(0);
                pipe.write_all(&bytes).is_ok()
            }
            Self::Socket(socket) => socket.send(tungstenite::Message::text(message)).is_ok(),
        }
    }
}

/// The calls that wait for an answer.
#[derive(Default)]
struct Pending {
    last_id: u64,
    /// Set when Chrome has ended, so no later call waits.
    ended: bool,
    waiting: HashMap<u64, Sender<Result<Value, ChromeError>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

impl Connection {
    fn over(wire: Wire) -> Self {
        Self(Arc::new(Shared {
            writer: Mutex::new(wire),
            pending: Mutex::default(),
        }))
    }

    /// Calls `method` and waits for its result, at most `patience`. While it
    /// waits, `is_cancelled` runs again and again. It may take its time, such
    /// as to ask the user, which does not count.
    pub(crate) fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        patience: Duration,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Value, ChromeError> {
        let (id, answer) = self.submit(session, method, params)?;
        let mut deadline = Instant::now() + patience;
        loop {
            match answer.recv_timeout(TICK) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Disconnected) => return Err(ChromeError::Ended),
                Err(RecvTimeoutError::Timeout) => {}
            }
            let before = Instant::now();
            let is_cancelled = is_cancelled();
            deadline += before.elapsed();
            let given_up = if is_cancelled {
                ChromeError::Cancelled
            } else if Instant::now() >= deadline {
                ChromeError::Timeout(method.to_string())
            } else {
                continue;
            };
            lock(&self.0.pending).waiting.remove(&id);
            return Err(given_up);
        }
    }

    /// Calls `method` without waiting. An event handler must use this: it
    /// runs on the thread that would hear the answer.
    pub(crate) fn send(&self, session: Option<&str>, method: &str, params: Value) {
        // A Chrome that has ended is noticed by the next call that waits.
        let _ = self.submit(session, method, params);
    }

    fn submit(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<(u64, Receiver<Result<Value, ChromeError>>), ChromeError> {
        let (sender, receiver) = channel();
        let id = {
            let mut pending = lock(&self.0.pending);
            if pending.ended {
                return Err(ChromeError::Ended);
            }
            pending.last_id += 1;
            let id = pending.last_id;
            pending.waiting.insert(id, sender);
            id
        };
        let mut message = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = session.into();
        }
        if !lock(&self.0.writer).send(message.to_string()) {
            lock(&self.0.pending).waiting.remove(&id);
            return Err(ChromeError::Ended);
        }
        Ok((id, receiver))
    }

    fn answer(&self, id: u64, message: &mut Value) {
        let Some(waiting) = lock(&self.0.pending).waiting.remove(&id) else {
            return;
        };
        let result = match message.get("error") {
            Some(error) => Err(ChromeError::Refused(
                error["message"]
                    .as_str()
                    .unwrap_or("unknown error")
                    .to_string(),
            )),
            None => Ok(message["result"].take()),
        };
        // The caller may have given up.
        let _ = waiting.send(result);
    }

    /// Gives a message of Chrome to the call or the handler it is for.
    fn take_in(&self, message: &[u8], on_event: &mut dyn FnMut(&Connection, Event<'_>)) {
        let Ok(mut message) = serde_json::from_slice::<Value>(message) else {
            return;
        };
        if let Some(id) = message["id"].as_u64() {
            self.answer(id, &mut message);
        } else if let Some(method) = message["method"].as_str() {
            on_event(
                self,
                Event {
                    method,
                    params: &message["params"],
                    session: message["sessionId"].as_str(),
                },
            );
        }
    }

    fn end(&self) {
        let mut pending = lock(&self.0.pending);
        pending.ended = true;
        pending.waiting.clear();
    }

    pub(crate) fn has_ended(&self) -> bool {
        lock(&self.0.pending).ended
    }
}

/// Reads messages until Chrome closes the pipe.
fn listen(
    connection: &Connection,
    messages: PipeReader,
    on_event: &mut dyn FnMut(&Connection, Event<'_>),
) {
    let mut messages = BufReader::new(messages);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        match messages.read_until(0, &mut bytes) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if bytes.last() == Some(&0) {
            bytes.pop();
        }
        connection.take_in(&bytes, on_event);
    }
    connection.end();
}

/// A running Chrome, ended when dropped.
pub(crate) struct Chrome {
    child: Child,
    connection: Connection,
}

impl Chrome {
    /// Starts `program` with `arguments` and only the variables in `env`.
    /// Its profile is `profile`. `on_event` runs on a thread of its own.
    pub(crate) fn start(
        program: &Path,
        arguments: &[String],
        env: &[(String, String)],
        profile: &Path,
        mut on_event: impl FnMut(&Connection, Event<'_>) + Send + 'static,
    ) -> Result<Self, ChromeError> {
        let failed = |err: io::Error| ChromeError::Start(err.to_string());
        let (commands, writer) = io::pipe().map_err(failed)?;
        let (messages, reports) = io::pipe().map_err(failed)?;
        // Out of the way of 3 and 4, which the child fills below.
        let commands = above_standard(commands.into()).map_err(failed)?;
        let reports = above_standard(reports.into()).map_err(failed)?;
        let (from, to) = (commands.as_raw_fd(), reports.as_raw_fd());

        let mut command = Command::new(program);
        command
            .args(arguments)
            .arg("--remote-debugging-pipe")
            .arg(format!("--user-data-dir={}", profile.display()))
            .env_clear()
            .envs(env.iter().map(|(name, value)| (name, value)))
            .current_dir(profile)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Its own group: a Ctrl+C in Socium's terminal is not for it,
            // and its helpers end with it.
            .process_group(0);
        // SAFETY: only the async-signal-safe dup2 runs after the fork. Both
        // descriptors stay open in the parent until the child has started,
        // and lie above the two that are replaced.
        unsafe {
            command.pre_exec(move || {
                for (source, target) in [(from, COMMANDS_FD), (to, MESSAGES_FD)] {
                    if libc::dup2(source, target) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let child = command.spawn().map_err(failed)?;
        // Only Chrome holds these ends now, so its end closes the pipe.
        drop((commands, reports));

        let connection = Connection::over(Wire::Pipe(writer));
        let listener = connection.clone();
        std::thread::spawn(move || listen(&listener, messages, &mut on_event));
        Ok(Self { child, connection })
    }

    pub(crate) fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Asks it to close and waits at most `patience`, so that it writes what
    /// its profile keeps, such as a login. Dropping it ends it at once.
    #[expect(
        clippy::disallowed_methods,
        reason = "Chrome may close its pipes before it wrote its profile, and only Linux has a descriptor for the exit of a child"
    )]
    pub(crate) fn close(&mut self, patience: Duration) {
        self.connection.send(None, "Browser.close", json!({}));
        let deadline = Instant::now() + patience;
        while self.is_running() && Instant::now() < deadline {
            std::thread::sleep(TICK);
        }
    }

    /// Whether it still runs.
    pub(crate) fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Chrome {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait()
            && let Ok(group) = i32::try_from(self.child.id())
        {
            // SAFETY: the child was started as the leader of its own group
            // and has not been waited for, so the ID still names that group.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
            let _ = self.child.wait();
        }
    }
}

/// `fd` as a descriptor above the ones a child is given.
fn above_standard(fd: OwnedFd) -> io::Result<OwnedFd> {
    // SAFETY: `fd` is open; the call makes a new descriptor and leaves it.
    let copy = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, MESSAGES_FD + 1) };
    if copy < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call above returned this descriptor, and nothing else
    // owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATIENCE: Duration = Duration::from_secs(10);

    /// A program that speaks the protocol by `script`, a Python body with
    /// `read()` and `write(message)`.
    fn fake(script: &str) -> (tempfile::TempDir, Chrome, Receiver<String>) {
        let dir = tempfile::tempdir().unwrap();
        let script_file = dir.path().join("chrome.py");
        let path = crate::host::search_path().unwrap();
        let python = std::env::split_paths(&path)
            .map(|dir| dir.join("python3"))
            .find(|path| path.is_file())
            .unwrap();
        std::fs::write(
            &script_file,
            format!(
                "import json, os\n\
                 rest = b''\n\
                 def read():\n    \
                     global rest\n    \
                     while b'\\0' not in rest:\n        \
                         part = os.read(3, 65536)\n        \
                         if not part: raise SystemExit\n        \
                         rest += part\n    \
                     one, rest = rest.split(b'\\0', 1)\n    \
                     return json.loads(one)\n\
                 def write(message):\n    \
                     os.write(4, json.dumps(message).encode() + b'\\0')\n\
                 {script}\n"
            ),
        )
        .unwrap();
        let arguments = [script_file.display().to_string()];
        let env = [
            ("PATH".to_string(), path.to_string_lossy().into_owned()),
            ("SHOWN".to_string(), "yes".to_string()),
        ];
        let (heard, events) = channel();
        // Python reads the script. Run by itself, a file just written is busy
        // while another test starts a program.
        let chrome = Chrome::start(&python, &arguments, &env, dir.path(), move |_, event| {
            let _ = heard.send(format!("{} {}", event.method, event.params));
        })
        .unwrap();
        (dir, chrome, events)
    }

    fn call(chrome: &Chrome, method: &str) -> Result<Value, ChromeError> {
        chrome
            .connection()
            .call(None, method, json!({}), PATIENCE, &|| false)
    }

    #[test]
    fn answers_reach_their_calls_and_events_the_handler() {
        let (_dir, chrome, events) = fake(
            "a = read(); b = read()\n\
             write({'method': 'Page.loaded', 'params': {'n': 1}})\n\
             write({'id': b['id'], 'error': {'message': 'No such page'}})\n\
             write({'id': a['id'], 'result': {'session': a.get('sessionId')}})\n\
             read()",
        );
        let connection = chrome.connection().clone();
        let first = connection.submit(Some("S1"), "One", json!({})).unwrap().1;

        assert_eq!(
            call(&chrome, "Two"),
            Err(ChromeError::Refused("No such page".into()))
        );
        assert_eq!(
            first.recv_timeout(PATIENCE).unwrap(),
            Ok(json!({"session": "S1"}))
        );
        assert_eq!(
            events.recv_timeout(PATIENCE).unwrap(),
            "Page.loaded {\"n\":1}"
        );
    }

    #[test]
    fn it_gets_only_the_variables_it_is_given() {
        let (_dir, chrome, _events) =
            fake("a = read()\nwrite({'id': a['id'], 'result': sorted(os.environ)})\nread()");
        let names = call(&chrome, "Env").unwrap();
        let names: Vec<&str> = names
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            // Python sets this one itself.
            .filter(|name| *name != "LC_CTYPE")
            .collect();
        assert_eq!(names, ["PATH", "SHOWN"]);
    }

    #[test]
    fn a_call_ends_when_chrome_does() {
        let (_dir, mut chrome, _events) = fake("read()");
        assert_eq!(call(&chrome, "One"), Err(ChromeError::Ended));
        assert_eq!(call(&chrome, "Two"), Err(ChromeError::Ended));
        let _ = chrome.child.wait();
        assert!(!chrome.is_running());
    }

    #[test]
    fn it_may_finish_what_it_does_when_it_is_closed() {
        let (dir, mut chrome, _events) = fake(
            "import time\n\
             if read()['method'] == 'Browser.close':\n    \
                 time.sleep(0.2); open('kept', 'w').close()",
        );
        chrome.close(PATIENCE);
        assert!(!chrome.is_running());
        assert!(dir.path().join("kept").exists());

        let (_dir, mut chrome, _events) = fake("while True: read()");
        chrome.close(TICK);
        assert!(chrome.is_running());
    }

    /// The caller may ask the user meanwhile, who answers when they like.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the caller takes longer than the limit on purpose"
    )]
    fn time_the_caller_takes_does_not_count_as_waiting() {
        // It answers only once the caller is done with what took it long.
        let (_dir, chrome, _events) = fake(
            "a = read(); write({'id': a['id'], 'result': 'up'})\n\
             a = read(); read()\n\
             write({'id': a['id'], 'result': 'late'})\n\
             read()",
        );
        let connection = chrome.connection();
        // Its start does not count either.
        let up = connection.call(None, "Up", json!({}), PATIENCE, &|| false);
        assert_eq!(up, Ok(json!("up")));
        let patience = Duration::from_secs(1);
        let has_asked = std::cell::Cell::new(false);
        let answer = connection.call(None, "One", json!({}), patience, &|| {
            if !has_asked.replace(true) {
                std::thread::sleep(patience + TICK * 2);
                connection.send(None, "Done", json!({}));
            }
            false
        });
        assert_eq!(answer, Ok(json!("late")));
    }

    #[test]
    fn a_wait_stops_on_cancel_and_at_its_limit() {
        let (_dir, chrome, _events) = fake("while True: read()");
        let connection = chrome.connection();
        assert_eq!(
            connection.call(None, "One", json!({}), PATIENCE, &|| true),
            Err(ChromeError::Cancelled)
        );
        assert_eq!(
            connection.call(None, "Two", json!({}), TICK, &|| false),
            Err(ChromeError::Timeout("Two".into()))
        );
    }
}
