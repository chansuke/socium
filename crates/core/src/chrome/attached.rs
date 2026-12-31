//! A connection to the Chrome the user already runs. They allow it at
//! chrome://inspect/#remote-debugging, and Chrome asks them again for each
//! connection. Ending the connection leaves that Chrome as it is.
use super::{ChromeError, Connection, Event, TICK, Wire};
use std::io::ErrorKind;
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};
use tungstenite::protocol::{Role, WebSocketConfig};
use tungstenite::{HandshakeError, Message, WebSocket};

/// Where Chrome writes the port it listens on, in its user data directory.
const PORT_FILE: &str = "DevToolsActivePort";
const HOW_TO_ALLOW: &str = "Ask the user to open chrome://inspect/#remote-debugging in their Chrome (144 or later) and allow remote debugging there";

pub(crate) struct Attached {
    connection: Connection,
    stream: TcpStream,
}

impl Attached {
    /// Connects to the Chrome that uses one of `data_dirs`, the first that
    /// listens. Waits at most `patience` for the user to allow it.
    pub(crate) fn open(
        data_dirs: &[PathBuf],
        patience: Duration,
        is_cancelled: &dyn Fn() -> bool,
        mut on_event: impl FnMut(&Connection, Event<'_>) + Send + 'static,
    ) -> Result<Self, ChromeError> {
        let (stream, url) = data_dirs
            .iter()
            .filter_map(|dir| {
                let (port, path) = endpoint(dir)?;
                // The file outlives a Chrome that has ended.
                let stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
                Some((stream, format!("ws://127.0.0.1:{port}{path}")))
            })
            .next()
            .ok_or_else(|| {
                ChromeError::Attach(format!(
                    "no running Chrome accepts connections. {HOW_TO_ALLOW}"
                ))
            })?;
        let failed = |err: std::io::Error| ChromeError::Attach(err.to_string());
        let _ = stream.set_nodelay(true);
        let writer = stream.try_clone().map_err(failed)?;
        let shaking = stream.try_clone().map_err(failed)?;

        // Chrome answers once the user has, so this waits on a thread.
        let (sender, receiver) = channel();
        std::thread::spawn(move || {
            let shaken =
                tungstenite::client::client_with_config(url.as_str(), shaking, Some(config()));
            let _ = sender.send(shaken.map(|(socket, _)| socket).map_err(refusal));
        });
        let deadline = Instant::now() + patience;
        let socket = loop {
            let given_up = match receiver.recv_timeout(TICK) {
                Ok(Ok(socket)) => break socket,
                Ok(Err(why)) => ChromeError::Attach(why),
                Err(RecvTimeoutError::Disconnected) => ChromeError::Ended,
                Err(RecvTimeoutError::Timeout) if is_cancelled() => ChromeError::Cancelled,
                Err(RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                    ChromeError::Attach(
                        "the user did not answer Chrome's question about the connection in time"
                            .into(),
                    )
                }
                Err(RecvTimeoutError::Timeout) => continue,
            };
            // Ends the thread too.
            let _ = stream.shutdown(Shutdown::Both);
            return Err(given_up);
        };

        // One end only reads and the other only writes, so neither waits for
        // the other. Chrome sends no pings that the reading end would answer.
        let writer = WebSocket::from_raw_socket(writer, Role::Client, Some(config()));
        let connection = Connection::over(Wire::Socket(Box::new(writer)));
        let listener = connection.clone();
        std::thread::spawn(move || listen(&listener, socket, &mut on_event));
        Ok(Self { connection, stream })
    }

    pub(crate) fn connection(&self) -> &Connection {
        &self.connection
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        // Chrome lets go of every tab when the connection ends.
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

fn listen(
    connection: &Connection,
    mut socket: WebSocket<TcpStream>,
    on_event: &mut dyn FnMut(&Connection, Event<'_>),
) {
    loop {
        match socket.read() {
            Ok(Message::Text(text)) => connection.take_in(text.as_bytes(), on_event),
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(err)) if err.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    connection.end();
}

/// A screenshot comes as one message.
fn config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(256 << 20))
        .max_frame_size(Some(256 << 20))
}

/// The port and the path that the Chrome of `data_dir` listens on.
fn endpoint(data_dir: &Path) -> Option<(u16, String)> {
    let text = std::fs::read_to_string(data_dir.join(PORT_FILE)).ok()?;
    let mut lines = text.lines().map(str::trim);
    let port = lines.next()?.parse().ok().filter(|port| *port != 0)?;
    let path = lines
        .next()
        .filter(|path| path.starts_with("/devtools/browser/"))?;
    Some((port, path.to_string()))
}

fn refusal<Side: tungstenite::handshake::HandshakeRole>(err: HandshakeError<Side>) -> String {
    match err {
        HandshakeError::Failure(tungstenite::Error::Http(answer)) => format!(
            "Chrome refused the connection ({}). The user may have declined it; do not retry without asking them",
            answer.status()
        ),
        HandshakeError::Failure(err) => {
            format!("Chrome did not take the connection: {err}. {HOW_TO_ALLOW}")
        }
        HandshakeError::Interrupted(_) => "the connection was interrupted".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::net::TcpListener;

    const PATIENCE: Duration = Duration::from_secs(10);

    fn data_dir(port: u16) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(PORT_FILE),
            format!("{port}\n/devtools/browser/some-id"),
        )
        .unwrap();
        dir
    }

    fn open(dirs: &[&Path], is_cancelled: &dyn Fn() -> bool) -> Result<Attached, ChromeError> {
        let dirs: Vec<PathBuf> = dirs.iter().map(|dir| dir.to_path_buf()).collect();
        Attached::open(&dirs, PATIENCE, is_cancelled, |_, _| {})
    }

    #[test]
    fn it_speaks_to_the_chrome_that_listens() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let dir = data_dir(listener.local_addr().unwrap().port());
        // Left behind by a Chrome that has ended.
        let gone = TcpListener::bind("127.0.0.1:0").unwrap();
        let stale = data_dir(gone.local_addr().unwrap().port());
        drop(gone);
        let served = std::thread::spawn(move || {
            let mut socket = tungstenite::accept(listener.accept().unwrap().0).unwrap();
            let Message::Text(text) = socket.read().unwrap() else {
                panic!("not text");
            };
            let call: Value = serde_json::from_str(&text).unwrap();
            // Longer than a frame may be unless the limit is raised.
            let long = "x".repeat(20 << 20);
            for message in [
                json!({"method": "Page.loaded", "params": {"n": 1}}),
                json!({"id": call["id"], "result": {"data": long}}),
            ] {
                socket.send(Message::text(message.to_string())).unwrap();
            }
            // Ends once the other side is dropped.
            assert!(socket.read().is_err());
        });
        let (heard, events) = channel();
        let dirs = [stale.path().to_path_buf(), dir.path().to_path_buf()];
        let attached = Attached::open(&dirs, PATIENCE, &|| false, move |_, event| {
            let _ = heard.send(event.method.to_string());
        })
        .unwrap();
        let answer = attached
            .connection()
            .call(None, "One", json!({}), PATIENCE, &|| false)
            .unwrap();
        assert_eq!(answer["data"].as_str().unwrap().len(), 20 << 20);
        assert_eq!(events.recv_timeout(PATIENCE).unwrap(), "Page.loaded");
        assert!(!attached.connection().has_ended());
        drop(attached);
        served.join().unwrap();
    }

    #[test]
    fn it_says_how_to_allow_it_when_no_chrome_listens() {
        let empty = tempfile::tempdir().unwrap();
        let broken = tempfile::tempdir().unwrap();
        std::fs::write(broken.path().join(PORT_FILE), "9222\n/elsewhere").unwrap();
        let err = open(&[empty.path(), broken.path()], &|| false)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("chrome://inspect"), "{err}");
    }

    #[test]
    fn a_refusal_and_a_cancelled_wait_end_it() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let dir = data_dir(listener.local_addr().unwrap().port());
        // The user has not answered: nothing comes back.
        assert!(matches!(
            open(&[dir.path()], &|| true),
            Err(ChromeError::Cancelled)
        ));
        drop(listener.accept().unwrap());
        let refuses = std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};
            let mut stream = listener.accept().unwrap().0;
            let _ = stream.read(&mut [0; 4096]).unwrap();
            stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        let err = open(&[dir.path()], &|| false).err().unwrap().to_string();
        assert!(err.contains("declined"), "{err}");
        refuses.join().unwrap();
    }
}
