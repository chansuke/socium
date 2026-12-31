//! Using the Chrome the user already runs, with their logins (ADR 27). All
//! of it is within reach of the connection, so whatever Socium sets here is
//! set for its own tabs only, and the user's are let go without a look.
use super::{Running, START_PATIENCE, VIEWPORT, World, auto_attach_pages};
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
        state.starts
    };
    let hearing = world.clone();
    let attached = Attached::open(
        data_dirs,
        ALLOW_PATIENCE,
        &|| control.is_cancelled(),
        move |connection, event| {
            if hearing.lock().starts == this_start {
                hearing.hear(connection, &event);
            }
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
    world.lock().expects_tab = true;
    let made = connection
        .call(
            None,
            "Target.createTarget",
            new_window(),
            START_PATIENCE,
            &|| control.is_cancelled(),
        )
        .map_err(|err| err.to_string())?;
    let target = made["targetId"].as_str().unwrap_or_default();
    world
        .wait(START_PATIENCE, control, |state| {
            state.tabs.iter().any(|tab| tab.target == target)
        })
        .then_some(())
        .ok_or_else(|| "Chrome opened no tab for Socium".into())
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
