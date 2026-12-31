//! Asking the user before the model uses a site of the web (ADR 27). A page
//! that goes to another site stands still, before anything is sent, until
//! the user has answered.
use super::web::Decision;
use super::{Driver, World, note_down};
use crate::access::{Grant, SiteAccess, SiteGrant};
use crate::constants::BROWSER_TOOL_NAME;
use crate::progress::AgentProgress;
use crate::providers::toolset::portable_input;
use crate::tool_error::ToolError;
use serde_json::json;
use std::time::{Duration, Instant};

/// Most of a URL that a question or a note shows at its start. The user
/// sees the rest as a count, so nothing long hides unseen.
const MAX_URL: usize = 2_000;

/// A page that waits to go to another site.
pub(super) struct Held {
    pub(super) tab: u32,
    pub(super) session: String,
    /// The request, as Chrome names it.
    pub(super) request: String,
    pub(super) method: String,
    pub(super) url: String,
}

/// What the model needs to do `action` to a page of the web, if anything.
pub(super) fn needed(action: &str) -> Option<SiteAccess> {
    match action {
        "read_page" | "find" | "get_page_text" | "screenshot" | "zoom" | "scroll" | "scroll_to"
        | "read_console" | "read_network" => Some(SiteAccess::Read),
        // These leave the page alone.
        "wait" | "switch_tab" | "close_tab" => None,
        // Also for one that is added later and not listed here.
        _ => Some(SiteAccess::Operate),
    }
}

pub(super) fn shown(url: &str) -> String {
    match url.char_indices().nth(MAX_URL) {
        Some((end, _)) => format!(
            "{} (and {} more characters)",
            &url[..end],
            url[end..].chars().count()
        ),
        None => url.to_string(),
    }
}

impl Driver<'_> {
    /// Lets the model use the page at `url` in `tab` as far as `access`,
    /// asking the user when nothing allows it yet.
    pub(super) fn require(
        &self,
        tab: Option<u32>,
        url: &str,
        access: SiteAccess,
        doing: &str,
    ) -> Result<(), ToolError> {
        let grant = match self.decide(tab, url, access) {
            Decision::Allowed => return Ok(()),
            Decision::Refused(why) => return Err(format!("Not opened: {why}").into()),
            Decision::Ask(grant) => grant,
        };
        self.ask(&grant, url, doing)?;
        match access {
            // Until the tab goes to another site.
            SiteAccess::Read => {
                if let Some(tab) = tab {
                    self.world().lock().leave.push((tab, grant));
                }
            }
            // For the rest of this call.
            SiteAccess::Operate => self.once.borrow_mut().push(grant),
        }
        Ok(())
    }

    /// Whether the model may read the page at `url` in `tab` without asking.
    pub(super) fn may_read(&self, tab: u32, url: &str) -> bool {
        url == "about:blank" || self.decide(Some(tab), url, SiteAccess::Read) == Decision::Allowed
    }

    fn decide(&self, tab: Option<u32>, url: &str, access: SiteAccess) -> Decision {
        let world = self.world();
        let Some(sites) = &world.sites else {
            return Decision::Allowed;
        };
        let state = world.lock();
        let once = self.once.borrow();
        sites.decide(url, access, &|grant| {
            crate::access::grants_cover(&state.leave_in(tab), grant)
                || once
                    .iter()
                    .any(|own| crate::access::grants_cover(&[Grant::Site(own.clone())], grant))
                || self.call.control.is_granted(grant)
        })
    }

    fn ask(&self, grant: &SiteGrant, url: &str, doing: &str) -> Result<(), ToolError> {
        let control = self.call.control;
        if !control.is_interactive() {
            return Err(format!(
                "Needs approval, but no one can answer here. Allow {} with browser.allow_origins in Socium's config.toml, or run it from the TUI.",
                grant.origin
            )
            .into());
        }
        let is_attached = self.browser.web().is_some_and(super::Web::is_attached);
        let logins = match is_attached {
            true => "in your own Chrome, with your logins there",
            false => "with the logins of Socium's own browser profile",
        };
        let permissions = match grant.access {
            SiteAccess::Read => format!(
                "Outside the sandbox, with network. The site gets the URL above. The model sees its pages, {logins}, and scrolls them"
            ),
            SiteAccess::Operate => format!(
                "Outside the sandbox, with network. The model clicks and types on the pages as you, {logins}. It may send, buy or change things there without asking again"
            ),
        };
        let approved = self.approve(
            &format!("The model wants to {doing} {}", shown(url)),
            &permissions,
            "",
            Some(Grant::Site(grant.clone())),
        );
        if approved {
            Ok(())
        } else {
            Err(format!(
                "The user did not allow {}. Do not ask for the same again; ask the user how to proceed if it is needed.",
                grant.origin
            )
            .into())
        }
    }

    /// Asks the user, who also sees `review` below the call.
    pub(super) fn approve(
        &self,
        reason: &str,
        permissions: &str,
        review: &str,
        grant: Option<Grant>,
    ) -> bool {
        let request = json!({
            "workspace": self.call.workspace_root,
            "tool_call_id": self.call.tool_use_id,
            "arguments": portable_input(BROWSER_TOOL_NAME, self.call.input),
            "reason": reason,
            "permissions": permissions,
            "review": review,
        });
        self.call.control.approve(
            BROWSER_TOOL_NAME,
            &request,
            grant,
            &mut |event: AgentProgress| (self.progress.borrow_mut())(event),
        )
    }

    /// Asks about every page that waits to go to another site, and lets it
    /// go on or stay where it is.
    pub(super) fn answer_held(&self) {
        loop {
            let held = {
                let mut state = self.world().lock();
                if state.held.is_empty() {
                    return;
                }
                state.held.remove(0)
            };
            let doing = if held.method == "GET" {
                "follow the page to"
            } else {
                "let the page send a form to"
            };
            let answer = self.require(Some(held.tab), &held.url, SiteAccess::Read, doing);
            // Without one, the page went with its Chrome.
            let Some(connection) = self.connection.borrow().clone() else {
                return;
            };
            match answer {
                Ok(()) => connection.send(
                    Some(&held.session),
                    "Fetch.continueRequest",
                    json!({"requestId": held.request}),
                ),
                Err(why) => {
                    connection.send(
                        Some(&held.session),
                        "Fetch.failRequest",
                        // The page before it stays.
                        json!({"requestId": held.request, "errorReason": "Aborted"}),
                    );
                    let mut state = self.world().lock();
                    note_down(&mut state.blocked, format!("{} ({why})", shown(&held.url)));
                    // A tab that was opened for it has nothing to show.
                    let is_empty =
                        |tab: &super::Tab| tab.session == held.session && tab.document.is_empty();
                    if state.tabs.len() > 1
                        && let Some(at) = state.tabs.iter().position(is_empty)
                    {
                        let tab = state.tabs.remove(at);
                        connection.send(
                            None,
                            "Target.closeTarget",
                            json!({"targetId": tab.target}),
                        );
                    }
                }
            }
        }
    }

    /// Waits until `is_met`, at most `patience`, and asks about pages that
    /// go to another site meanwhile. The time the user takes does not count.
    pub(super) fn wait(
        &self,
        patience: Duration,
        mut is_met: impl FnMut(&super::State) -> bool,
    ) -> bool {
        let mut left = patience;
        loop {
            let before = Instant::now();
            let mut has_met = false;
            self.world().wait(left, self.call.control, |state| {
                has_met = state.held.is_empty() && is_met(state);
                has_met || !state.held.is_empty()
            });
            if has_met {
                return true;
            }
            left = left.saturating_sub(before.elapsed());
            if self.world().lock().held.is_empty() {
                return false;
            }
            self.answer_held();
        }
    }
}

/// While a call runs, pages of the web go to another site only with leave.
/// Between calls they are the user's, who may be logging in.
pub(super) struct InUse<'a>(pub(super) &'a [&'a World]);

impl<'a> InUse<'a> {
    pub(super) fn start(worlds: &'a [&'a World]) -> Self {
        for world in worlds {
            world.lock().is_in_use = true;
        }
        Self(worlds)
    }
}

impl Drop for InUse<'_> {
    fn drop(&mut self) {
        for world in self.0 {
            world.lock().is_in_use = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_changes_a_page_needs_leave_to_operate() {
        for name in ["read_page", "screenshot", "scroll", "read_network"] {
            assert_eq!(needed(name), Some(SiteAccess::Read), "{name}");
        }
        for name in ["left_click", "type", "key", "form_input", "hover", "new"] {
            assert_eq!(needed(name), Some(SiteAccess::Operate), "{name}");
        }
        assert_eq!(needed("close_tab"), None);
    }

    #[test]
    fn a_long_url_says_how_much_it_leaves_out() {
        assert_eq!(shown("https://a.test/"), "https://a.test/");
        let long = format!("https://a.test/{}", "é".repeat(MAX_URL));
        assert!(shown(&long).ends_with("(and 15 more characters)"));
    }
}
