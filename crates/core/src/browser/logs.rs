//! What the pages of a tab wrote to the console and asked the network for,
//! kept until the model reads it. Values that look like credentials are left
//! out (ADR 27).
use serde_json::Value;
use std::collections::VecDeque;

/// Most entries of one kind that are kept; the oldest go first.
const MAX_ENTRIES: usize = 200;
const MAX_LINE: usize = 1_000;
const REDACTED: &str = "[redacted]";

#[derive(Default)]
pub(super) struct Logs {
    console: Kept<String>,
    network: Kept<Request>,
    /// Errors in the console the model was not told about yet.
    new_errors: usize,
}

struct Kept<T> {
    entries: VecDeque<T>,
    dropped: usize,
}

impl<T> Default for Kept<T> {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            dropped: 0,
        }
    }
}

impl<T> Kept<T> {
    fn push(&mut self, entry: T) {
        if self.entries.len() == MAX_ENTRIES {
            self.entries.pop_front();
            self.dropped += 1;
        }
        self.entries.push_back(entry);
    }

    /// `lines`, after a word on what was dropped since the last time.
    fn listed(&mut self, lines: Vec<String>, nothing: &str) -> String {
        let dropped = std::mem::take(&mut self.dropped);
        let mut lines = lines;
        if lines.is_empty() {
            lines.push(nothing.into());
        }
        if dropped > 0 {
            lines.insert(0, format!("({dropped} older entries were dropped)"));
        }
        lines.join("\n")
    }
}

struct Request {
    /// Chrome's ID. The script of a worker is asked for in the session of the
    /// page and answered in that of the worker, under the same ID.
    id: String,
    method: String,
    url: String,
    /// Seconds on Chrome's clock.
    started: f64,
    status: Option<u64>,
    kind: String,
    end: Option<End>,
}

enum End {
    Done(f64),
    Failed(String),
}

impl Request {
    fn line(&self) -> String {
        let mut line = format!("{} {}", self.method, self.url);
        if let Some(status) = self.status {
            line.push_str(&format!(" {status}"));
        }
        if !self.kind.is_empty() {
            line.push_str(&format!(" {}", self.kind));
        }
        line.push_str(&match &self.end {
            Some(End::Done(at)) => format!(" {:.0} ms", (at - self.started) * 1_000.0),
            Some(End::Failed(reason)) => format!(" failed: {reason}"),
            None => " pending".into(),
        });
        line
    }
}

impl Logs {
    /// Takes in an event of one of the tab's sessions, if it is a log.
    pub(super) fn hear(&mut self, method: &str, params: &Value) {
        match method {
            "Runtime.consoleAPICalled" => {
                let level = params["type"].as_str().unwrap_or("log");
                if matches!(
                    level,
                    "clear" | "startGroup" | "startGroupCollapsed" | "endGroup"
                ) {
                    return;
                }
                let words: Vec<_> = params["args"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(shown)
                    .collect();
                self.write(level, &words.join(" "), &params["stackTrace"]);
            }
            "Runtime.exceptionThrown" => {
                let details = &params["exceptionDetails"];
                let what = details["exception"]["description"]
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| shown(&details["exception"]));
                let text = details["text"].as_str().unwrap_or("Uncaught");
                self.write("error", &format!("{text} {what}"), &details["stackTrace"]);
            }
            "Log.entryAdded" => {
                let entry = &params["entry"];
                // What a worker writes comes from the worker as well.
                if entry["source"] == "worker" {
                    return;
                }
                let url = entry["url"].as_str().unwrap_or_default();
                // Chrome asks for it by itself, so its absence is no error
                // of the page.
                if url.ends_with("/favicon.ico") {
                    return;
                }
                let text = entry["text"].as_str().unwrap_or_default();
                let level = entry["level"].as_str().unwrap_or("info");
                self.write(level, &format!("{text} {url}"), &Value::Null);
            }
            _ => self.hear_network(method, params),
        }
    }

    fn hear_network(&mut self, method: &str, params: &Value) {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
        let id = text(&params["requestId"]);
        let at = params["timestamp"].as_f64().unwrap_or_default();
        let (verb, url) = match method {
            "Network.requestWillBeSent" => (
                text(&params["request"]["method"]),
                text(&params["request"]["url"]),
            ),
            "Network.webSocketCreated" => ("WebSocket".into(), text(&params["url"])),
            _ => {
                let request = self
                    .network
                    .entries
                    .iter_mut()
                    .rev()
                    .find(|request| request.id == id);
                if let Some(request) = request {
                    request.hear(method, params, at);
                }
                return;
            }
        };
        // A redirect goes on under the same ID.
        if let Some(status) = params["redirectResponse"]["status"].as_u64()
            && let Some(before) = self
                .network
                .entries
                .iter_mut()
                .rev()
                .find(|request| request.id == id)
        {
            before.status = Some(status);
            before.end = Some(End::Done(at));
        }
        if ["http:", "https:", "ws:", "wss:"]
            .iter()
            .any(|scheme| url.starts_with(scheme))
        {
            self.network.push(Request {
                id,
                method: verb,
                url: cut(&redact(&url)),
                started: at,
                status: None,
                kind: String::new(),
                end: None,
            });
        }
    }

    fn write(&mut self, level: &str, text: &str, stack: &Value) {
        if matches!(level, "error" | "assert") {
            self.new_errors += 1;
        }
        let mut line = format!("[{level}] {}", redact(text.trim()));
        let frame = &stack["callFrames"][0];
        if let Some(url) = frame["url"].as_str().filter(|url| !url.is_empty()) {
            let number = frame["lineNumber"].as_u64().unwrap_or_default() + 1;
            line.push_str(&format!(" ({}:{number})", redact(url)));
        }
        self.console.push(cut(&line));
    }

    /// The console since the last read.
    pub(super) fn read_console(&mut self) -> String {
        self.new_errors = 0;
        let lines = self.console.entries.drain(..).collect();
        self.console.listed(lines, "Nothing new in the console.")
    }

    /// The requests since the last read. One that is under way is listed
    /// again when it is done.
    pub(super) fn read_network(&mut self) -> String {
        let lines = self.network.entries.iter().map(Request::line).collect();
        self.network.entries.retain(|request| request.end.is_none());
        self.network.listed(lines, "No new requests.")
    }

    /// How many errors came since this was last asked.
    pub(super) fn take_new_errors(&mut self) -> usize {
        std::mem::take(&mut self.new_errors)
    }
}

impl Request {
    fn hear(&mut self, method: &str, params: &Value, at: f64) {
        match method {
            "Network.responseReceived" | "Network.webSocketHandshakeResponseReceived" => {
                let response = &params["response"];
                self.status = response["status"].as_u64();
                self.kind = response["mimeType"].as_str().unwrap_or_default().into();
                if self.method == "WebSocket" {
                    self.end = Some(End::Done(at));
                }
            }
            "Network.loadingFinished" => self.end = Some(End::Done(at)),
            // An error status may be followed by an abort of its body.
            "Network.loadingFailed" if self.status.is_some_and(|status| status >= 400) => {
                self.end = Some(End::Done(at));
            }
            "Network.loadingFailed" => {
                let reason = params["errorText"].as_str().unwrap_or("unknown");
                self.end = Some(End::Failed(reason.into()));
            }
            "Network.webSocketFrameError" => {
                let reason = params["errorMessage"].as_str().unwrap_or("unknown");
                self.end = Some(End::Failed(redact(reason)));
            }
            "Network.webSocketClosed" if self.end.is_none() => {
                self.end = Some(End::Failed("closed".into()));
            }
            _ => {}
        }
    }
}

/// A value of the page as the console shows it.
fn shown(value: &Value) -> String {
    match &value["value"] {
        Value::String(text) => return text.clone(),
        Value::Null => {}
        other => return other.to_string(),
    }
    let preview = &value["preview"];
    let is_plain = !matches!(value["subtype"].as_str(), Some("error" | "null" | "node"));
    if let Some(properties) = preview["properties"].as_array().filter(|_| is_plain) {
        let is_array = preview["subtype"] == "array";
        let mut parts: Vec<String> = properties
            .iter()
            .map(|property| {
                let value = property["value"].as_str().unwrap_or("…");
                let name = property["name"].as_str().unwrap_or_default();
                match (is_array, property["type"] == "string") {
                    (true, true) => format!("{value:?}"),
                    (true, false) => value.to_string(),
                    (false, true) => format!("{name}: {value:?}"),
                    (false, false) => format!("{name}: {value}"),
                }
            })
            .collect();
        if preview["overflow"] == true {
            parts.push("…".into());
        }
        let inside = parts.join(", ");
        return if is_array {
            format!("[{inside}]")
        } else {
            format!("{{{inside}}}")
        };
    }
    ["description", "type"]
        .iter()
        .find_map(|field| value[*field].as_str())
        .unwrap_or_default()
        .to_string()
}

fn cut(line: &str) -> String {
    match line.char_indices().nth(MAX_LINE) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_string(),
    }
}

/// `text` without the values that look like credentials: what follows a name
/// such as `token=`, what has the form of a known key, and the user part of
/// a URL.
pub(super) fn redact(text: &str) -> String {
    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '~' | '%');
    let end_of = |text: &str, belongs: &dyn Fn(char) -> bool| {
        text.find(|c| !belongs(c)).unwrap_or(text.len())
    };
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    let mut before = "";
    while !rest.is_empty() {
        let (gap, after) = rest.split_at(rest.find(is_word).unwrap_or(rest.len()));
        result.push_str(gap);
        let word = &after[..end_of(after, &is_word)];
        // A value may hold characters that end a word.
        let value = &after[..end_of(after, &|c| is_word(c) || matches!(c, '/' | '='))];
        let authority = after.split(['/', '?', '#', ' ', '"', '\'']).next();
        let user = authority.and_then(|authority| authority.rfind('@'));

        let is_value = if is_scheme(before) {
            // Not the next word of "a basic explanation".
            gap == " "
                && value
                    .trim_end_matches('.')
                    .contains(|c: char| !c.is_ascii_lowercase())
        } else {
            names_a_credential(before) && gap.contains(['=', ':']) && !is_scheme(word)
        };
        let secret = match user {
            Some(end) if gap.ends_with("://") => end,
            _ if is_value && value.len() >= 8 => value.len(),
            _ if has_key_form(word) => word.len(),
            _ => 0,
        };
        if secret > 0 {
            result.push_str(REDACTED);
            before = "";
            rest = &after[secret..];
        } else {
            result.push_str(word);
            before = word;
            rest = &after[word.len()..];
        }
    }
    result
}

/// Whether `word` is what a credential follows in an `Authorization` header.
fn is_scheme(word: &str) -> bool {
    word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic")
}

fn names_a_credential(word: &str) -> bool {
    let word = word.to_ascii_lowercase().replace(['-', '_'], "");
    [
        "token",
        "secret",
        "password",
        "passwd",
        "apikey",
        "authorization",
        "credential",
        "cookie",
        "signature",
        "jwt",
        "sessionid",
        "accesskey",
        "privatekey",
    ]
    .iter()
    .any(|name| word.ends_with(name))
}

fn has_key_form(word: &str) -> bool {
    let is_jwt = word.starts_with("eyJ") && word.matches('.').count() == 2;
    let has_prefix = [
        "sk-",
        "sk_",
        "pk_",
        "rk_",
        "ghp_",
        "gho_",
        "ghs_",
        "ghu_",
        "github_pat_",
        "glpat-",
        "xox",
        "AKIA",
        "ASIA",
        "AIza",
    ]
    .iter()
    .any(|prefix| word.starts_with(prefix));
    is_jwt || (has_prefix && word.len() >= 16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn credentials_are_left_out_and_the_rest_stays() {
        for (text, wanted) in [
            (
                "http://localhost:3000/a?access_token=abcdef123456&page=2",
                "http://localhost:3000/a?access_token=[redacted]&page=2",
            ),
            (
                "{\"apiKey\": \"abc/def+ghi==\", \"n\": 1}",
                "{\"apiKey\": \"[redacted]\", \"n\": 1}",
            ),
            (
                "Authorization: Bearer abc.def/ghi= sent",
                "Authorization: Bearer [redacted] sent",
            ),
            ("key sk-0000000000000000 used", "key [redacted] used"),
            ("got eyJhbGciOi.eyJzdWIi.c2ln here", "got [redacted] here"),
            (
                "http://sato:hunter2@localhost:3000/x",
                "http://[redacted]@localhost:3000/x",
            ),
            (
                "SyntaxError: Unexpected token '<', \"<!doctype \"... is not valid JSON",
                "SyntaxError: Unexpected token '<', \"<!doctype \"... is not valid JSON",
            ),
            ("予約 token の数 = 3", "予約 token の数 = 3"),
            ("a basic explanation", "a basic explanation"),
            ("http://localhost/@sato", "http://localhost/@sato"),
            ("", ""),
        ] {
            assert_eq!(redact(text), wanted);
        }
    }

    #[test]
    fn requests_are_listed_once_they_are_done_and_pending_ones_again() {
        let mut logs = Logs::default();
        let mut hear = |method: &str, params: Value| logs.hear(method, &params);
        let request = |id: &str, url: &str, at: f64| json!({"requestId": id, "timestamp": at, "request": {"method": "GET", "url": url}});
        hear(
            "Network.requestWillBeSent",
            request("1", "http://localhost:1/old", 1.0),
        );
        let mut moved = request("1", "http://localhost:1/new", 1.01);
        moved["redirectResponse"] = json!({"status": 302});
        hear("Network.requestWillBeSent", moved);
        hear(
            "Network.responseReceived",
            json!({"requestId": "1", "response": {"status": 200, "mimeType": "text/html"}}),
        );
        hear(
            "Network.loadingFinished",
            json!({"requestId": "1", "timestamp": 1.03}),
        );
        hear(
            "Network.requestWillBeSent",
            request("2", "http://localhost:1/slow", 2.0),
        );
        hear(
            "Network.requestWillBeSent",
            request("3", "data:text/plain,x", 2.0),
        );
        assert_eq!(
            logs.read_network(),
            "GET http://localhost:1/old 302 10 ms\nGET http://localhost:1/new 200 text/html 20 ms\nGET http://localhost:1/slow pending"
        );
        let failed = json!({"requestId": "2", "errorText": "net::ERR_FAILED"});
        logs.hear("Network.loadingFailed", &failed);
        assert_eq!(
            logs.read_network(),
            "GET http://localhost:1/slow failed: net::ERR_FAILED"
        );
        assert_eq!(logs.read_network(), "No new requests.");
    }

    #[test]
    fn a_page_that_writes_without_end_keeps_only_the_newest() {
        let mut logs = Logs::default();
        for number in 0..MAX_ENTRIES + 5 {
            let args = json!([{"type": "number", "value": number}]);
            let params = json!({"type": "error", "args": args});
            logs.hear("Runtime.consoleAPICalled", &params);
        }
        assert_eq!(logs.take_new_errors(), MAX_ENTRIES + 5);
        let read = logs.read_console();
        assert!(read.starts_with("(5 older entries were dropped)\n[error] 5\n"));
        assert_eq!(logs.read_console(), "Nothing new in the console.");
    }
}
