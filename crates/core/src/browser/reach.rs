//! Where the pages of a running Chrome may connect (ADR 27): nowhere, or to
//! servers on this machine, and in both cases to the hosts the user named.
use super::site::ORIGIN;
use reqwest::Url;

/// Names of this machine, as patterns for `matches_host`.
const LOOPBACK: &[&str] = &["localhost", "*.localhost", "127.0.0.1", "[::1]"];
const SITE_HOST: &str = "workspace.localhost";
/// The header Socium's own gateway puts on every response
/// (`apps/server/src/http.ts`). Its page has the approval buttons.
const GATEWAY_HEADER: &str = "socium-gateway";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Reach {
    /// Pages of the workspace, which Socium answers itself.
    #[default]
    Workspace,
    /// Servers on this machine.
    Localhost,
    /// Sites of the web, in a Chrome of their own.
    Web,
}

impl Reach {
    /// What a browser needs to open `url`; `None` when no browser opens it.
    pub(super) fn to_open(url: &str) -> Option<Self> {
        let url = web_url(url)?;
        if !url.username().is_empty() || url.password().is_some() {
            return None;
        }
        if url.origin().ascii_serialization() == ORIGIN {
            return Some(Self::Workspace);
        }
        is_local(&url).then_some(Self::Localhost)
    }

    /// Whether a page may ask for `url`. The site itself is not asked for
    /// this way.
    pub(super) fn allows(self, url: &str, hosts: &[String]) -> bool {
        web_url(url).is_some_and(|url| {
            let is_named = url
                .host_str()
                .is_some_and(|host| hosts.iter().any(|pattern| matches_host(pattern, host)));
            is_named || (self == Self::Localhost && is_local(&url))
        })
    }

    /// Chrome's rules for the names and addresses it connects to. They hold
    /// for what passes the protocol by as well, such as WebSockets.
    pub(super) fn resolver_rules(self, hosts: &[String]) -> String {
        let local = match self {
            // The web has no such rules: its Chrome is started without them.
            Self::Workspace | Self::Web => &[],
            Self::Localhost => LOOPBACK,
        };
        let mut rules: Vec<String> = local
            .iter()
            .copied()
            .chain(hosts.iter().map(String::as_str))
            .map(|host| format!("EXCLUDE {host}"))
            .collect();
        rules.push("MAP * ~NOTFOUND".into());
        rules.join(", ")
    }
}

fn web_url(url: &str) -> Option<Url> {
    Url::parse(url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
}

fn is_local(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        host != SITE_HOST && LOOPBACK.iter().any(|pattern| matches_host(pattern, host))
    })
}

/// `pattern` is a host, or `*.` and a domain for every host below it.
fn matches_host(pattern: &str, host: &str) -> bool {
    match pattern.strip_prefix('*') {
        Some(domain) => host.len() > domain.len() && host.ends_with(domain),
        None => pattern == host,
    }
}

/// Whether `headers`, as Chrome lists them, are from Socium's gateway.
pub(super) fn is_from_gateway(headers: &serde_json::Value) -> bool {
    headers.as_array().is_some_and(|headers| {
        headers.iter().any(|header| {
            header["name"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(GATEWAY_HEADER))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_site_and_this_machine_open() {
        for (url, reach) in [
            ("http://workspace.localhost/a?b#c", Some(Reach::Workspace)),
            ("http://workspace.localhost", Some(Reach::Workspace)),
            ("http://localhost:3000/", Some(Reach::Localhost)),
            ("https://app.localhost:3000/", Some(Reach::Localhost)),
            ("http://127.0.0.1:8000/", Some(Reach::Localhost)),
            ("http://[::1]:8000/", Some(Reach::Localhost)),
            ("https://workspace.localhost/", None),
            ("http://workspace.localhost:8080/", None),
            ("http://workspace.localhost@example.com/", None),
            ("http://user:pass@localhost:3000/", None),
            ("http://localhost.example.com/", None),
            ("http://notlocalhost/", None),
            ("http://192.168.0.10/", None),
            ("http://0.0.0.0:3000/", None),
            ("file:///etc/hostname", None),
            ("javascript:alert(1)", None),
            ("localhost:3000", None),
        ] {
            assert_eq!(Reach::to_open(url), reach, "{url}");
        }
    }

    #[test]
    fn a_page_asks_only_for_what_its_browser_reaches() {
        let hosts = ["cdn.example.com".to_string(), "*.fonts.example".to_string()];
        for (url, from_site, from_local) in [
            ("http://localhost:8000/api", false, true),
            ("http://workspace.localhost:81/", false, false),
            ("https://cdn.example.com/lib.js", true, true),
            ("https://a.b.fonts.example/x", true, true),
            ("https://fonts.example/x", false, false),
            ("https://evil-cdn.example.com/", false, false),
            ("https://example.com/", false, false),
            ("ftp://localhost/", false, false),
        ] {
            assert_eq!(Reach::Workspace.allows(url, &hosts), from_site, "{url}");
            assert_eq!(Reach::Localhost.allows(url, &hosts), from_local, "{url}");
        }
        assert_eq!(Reach::Workspace.resolver_rules(&[]), "MAP * ~NOTFOUND");
        assert_eq!(
            Reach::Localhost.resolver_rules(&hosts[..1]),
            "EXCLUDE localhost, EXCLUDE *.localhost, EXCLUDE 127.0.0.1, EXCLUDE [::1], EXCLUDE cdn.example.com, MAP * ~NOTFOUND"
        );
    }
}
