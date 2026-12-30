//! Which sites of the web the model may use (ADR 27): what the settings
//! allow or deny, what is never opened, and what the user is asked about.
use crate::access::{Grant, SiteAccess, SiteGrant};
use crate::settings::BrowserSettings;
use reqwest::Url;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Endings of names that mean this machine or the network it is in.
const LOCAL_ENDINGS: &[&str] = &[".localhost", ".local", ".internal", ".home.arpa"];

#[derive(Debug, Clone, Default)]
pub(super) struct Sites {
    allowed: Vec<String>,
    denied: Vec<String>,
}

/// What to do before the model uses a page.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Allowed,
    /// The user has to allow this first.
    Ask(SiteGrant),
    /// No answer of the user changes it; the text says why.
    Refused(String),
}

impl Sites {
    pub(super) fn new(settings: &BrowserSettings) -> Self {
        Self {
            allowed: settings.allow_origins.clone(),
            denied: settings.deny_origins.clone(),
        }
    }

    /// Whether the model may use the page at `url` as far as `access`.
    pub(super) fn decide(
        &self,
        url: &str,
        access: SiteAccess,
        is_granted: &dyn Fn(&Grant) -> bool,
    ) -> Decision {
        let Some(url) = Url::parse(url)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
        else {
            return Decision::Refused("only http and https pages open".into());
        };
        if !url.username().is_empty() || url.password().is_some() {
            return Decision::Refused(
                "a URL with a user name or password in it does not open".into(),
            );
        }
        let origin = url.origin().ascii_serialization();
        // Before anything that allows, so a denied site stays denied.
        if self.denied.contains(&origin) {
            return Decision::Refused(format!(
                "{origin} is denied by browser.deny_origins in Socium's config.toml; do not retry it"
            ));
        }
        if self.allowed.contains(&origin) {
            return Decision::Allowed;
        }
        if is_private(&url) {
            return Decision::Refused(format!(
                "{origin} is on this machine or a private network. The user can allow it with browser.allow_origins in Socium's config.toml"
            ));
        }
        let grant = SiteGrant { origin, access };
        if is_granted(&Grant::Site(grant.clone())) {
            Decision::Allowed
        } else {
            Decision::Ask(grant)
        }
    }
}

/// Whether `url` names this machine or an address no public site has. A
/// public name may still lead to one; Chrome's own checks are for that.
fn is_private(url: &Url) -> bool {
    // Parsing the URL wrote every form of an IPv4 address in the usual one.
    let host = url.host_str().unwrap_or_default();
    match host.trim_matches(['[', ']']).parse() {
        Ok(IpAddr::V4(address)) => is_private_v4(address),
        Ok(IpAddr::V6(address)) => is_private_v6(address),
        Err(_) => {
            let name = host.trim_end_matches('.');
            // A name without a dot is one of the local network.
            !name.contains('.') || LOCAL_ENDINGS.iter().any(|ending| name.ends_with(ending))
        }
    }
}

fn is_private_v4(address: Ipv4Addr) -> bool {
    let [first, second, ..] = address.octets();
    first == 0
        || address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_multicast()
        || address.is_broadcast()
        // Shared by the customers of a provider, and by VPNs.
        || (first == 100 && (64..128).contains(&second))
}

fn is_private_v6(address: Ipv6Addr) -> bool {
    // An IPv4 address in the clothes of an IPv6 one.
    if let Some(address) = address.to_ipv4() {
        return is_private_v4(address);
    }
    address.is_unique_local() || address.is_unicast_link_local() || address.is_multicast()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sites(allowed: &[&str], denied: &[&str]) -> Sites {
        let owned = |origins: &[&str]| origins.iter().map(ToString::to_string).collect();
        Sites {
            allowed: owned(allowed),
            denied: owned(denied),
        }
    }

    fn nothing(_: &Grant) -> bool {
        false
    }

    fn asks(origin: &str, access: SiteAccess) -> Decision {
        Decision::Ask(SiteGrant {
            origin: origin.into(),
            access,
        })
    }

    #[test]
    fn a_site_is_asked_about_by_its_origin() {
        let sites = sites(&["https://docs.example.com"], &["https://bad.example.com"]);
        for (url, decision) in [
            ("https://docs.example.com/a?b#c", Decision::Allowed),
            (
                "http://docs.example.com/",
                asks("http://docs.example.com", SiteAccess::Read),
            ),
            (
                "https://docs.example.com:8443/",
                asks("https://docs.example.com:8443", SiteAccess::Read),
            ),
            (
                "https://docs.example.com.evil.test/",
                asks("https://docs.example.com.evil.test", SiteAccess::Read),
            ),
            (
                "https://EXAMPLE.com:443/x",
                asks("https://example.com", SiteAccess::Read),
            ),
            (
                "https://8.8.8.8/",
                asks("https://8.8.8.8", SiteAccess::Read),
            ),
        ] {
            assert_eq!(
                sites.decide(url, SiteAccess::Read, &nothing),
                decision,
                "{url}"
            );
        }
        let denied = sites.decide("https://bad.example.com/", SiteAccess::Read, &|_| true);
        assert!(matches!(denied, Decision::Refused(why) if why.contains("deny_origins")));
    }

    #[test]
    fn leave_to_read_is_no_leave_to_operate() {
        let granted = |access: SiteAccess| {
            move |grant: &Grant| {
                crate::access::grants_cover(
                    &[Grant::Site(SiteGrant {
                        origin: "https://example.com".into(),
                        access,
                    })],
                    grant,
                )
            }
        };
        let decide = |granted: &dyn Fn(&Grant) -> bool, url: &str, access| {
            Sites::default().decide(url, access, granted)
        };
        let (reads, operates) = (granted(SiteAccess::Read), granted(SiteAccess::Operate));
        let url = "https://example.com/form";
        assert_eq!(decide(&reads, url, SiteAccess::Read), Decision::Allowed);
        assert_eq!(
            decide(&reads, url, SiteAccess::Operate),
            asks("https://example.com", SiteAccess::Operate)
        );
        assert_eq!(decide(&operates, url, SiteAccess::Read), Decision::Allowed);
        assert_eq!(
            decide(&operates, url, SiteAccess::Operate),
            Decision::Allowed
        );
        assert_eq!(
            decide(&operates, "https://www.example.com/", SiteAccess::Read),
            asks("https://www.example.com", SiteAccess::Read)
        );
    }

    #[test]
    fn this_machine_and_private_networks_open_only_when_named() {
        for url in [
            "http://localhost/",
            "http://app.localhost:3000/",
            "http://workspace.localhost/",
            "http://127.0.0.1/",
            "http://127.1/",
            "http://2130706433/",
            "http://0x7f.0.0.1/",
            "http://0.0.0.0/",
            "http://10.0.0.1/",
            "http://172.16.0.1/",
            "http://192.168.0.1/",
            "http://169.254.169.254/latest/meta-data",
            "http://100.100.100.100/",
            "http://[::1]/",
            "http://[::]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[fd00::1]/",
            "http://[fe80::1]/",
            "http://router/",
            "http://localhost./",
            "http://printer.local/",
            "http://metadata.google.internal/",
        ] {
            // Not even with everything granted.
            let decision = Sites::default().decide(url, SiteAccess::Read, &|_| true);
            assert!(
                matches!(&decision, Decision::Refused(why) if why.contains("allow_origins")),
                "{url}: {decision:?}"
            );
        }
        let named = sites(&["http://192.168.0.1", "http://router"], &[]);
        for url in ["http://192.168.0.1/status", "http://router/"] {
            assert_eq!(
                named.decide(url, SiteAccess::Operate, &nothing),
                Decision::Allowed
            );
        }
    }

    #[test]
    fn other_schemes_and_urls_with_a_login_never_open() {
        for url in [
            "file:///etc/hostname",
            "chrome://settings",
            "javascript:alert(1)",
            "data:text/html,x",
            "view-source:https://example.com/",
            "about:blank",
            "https://user:pass@example.com/",
            "https://example.com@evil.test/",
            "example.com",
        ] {
            let decision = Sites::default().decide(url, SiteAccess::Read, &|_| true);
            assert!(
                matches!(decision, Decision::Refused(_)),
                "{url}: {decision:?}"
            );
        }
    }
}
