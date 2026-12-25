use std::str::FromStr;

use axum::http::{header, uri::Authority, HeaderMap};
use url::{Host, Url};

/// The scheme, host, and optional port of the browser-facing URL.
#[derive(Clone, Debug)]
pub struct BrowserOrigin {
    serialized: String,
    https: bool,
    loopback: bool,
}

impl BrowserOrigin {
    pub fn is_https(&self) -> bool {
        self.https
    }

    pub fn is_loopback(&self) -> bool {
        self.loopback
    }
}

impl FromStr for BrowserOrigin {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        const ERROR: &str =
            "expected an HTTP(S) origin without credentials, a path, query, or fragment";
        let url = Url::parse(value).map_err(|_| ERROR)?;
        let (scheme, authority) = value.split_once("://").ok_or(ERROR)?;
        let authority = authority.strip_suffix('/').unwrap_or(authority);
        // Check the original authority as well: URL parsing normalizes away
        // some paths and an empty userinfo, neither of which belongs here.
        if !matches!(url.scheme(), "http" | "https")
            || !scheme.eq_ignore_ascii_case(url.scheme())
            || authority.contains(['@', '/', '\\', '?', '#'])
        {
            return Err(ERROR);
        }
        let loopback = match url.host().ok_or(ERROR)? {
            Host::Domain("localhost") => true,
            Host::Ipv4(ip) => ip.is_loopback(),
            Host::Ipv6(ip) => ip.is_loopback(),
            Host::Domain(_) => false,
        };
        Ok(Self {
            serialized: url.origin().ascii_serialization(),
            https: url.scheme() == "https",
            loopback,
        })
    }
}

/// Origin policy for a single viewer of a live desktop.
#[derive(Clone, Debug)]
pub enum DesktopAccess {
    /// Exact browser origin, independent of the backend Host or proxy headers.
    Origin(BrowserOrigin),
    /// SSH forwarding may choose its own local port on 127.0.0.1.
    SshLoopback,
}

impl DesktopAccess {
    pub(crate) fn allows(&self, headers: &HeaderMap, native_tls: bool) -> bool {
        let origins = headers.get_all(header::ORIGIN);
        let mut origins = origins.iter();
        let Some(origin) = origins.next().and_then(|value| value.to_str().ok()) else {
            return false;
        };
        if origins.next().is_some() {
            return false;
        }
        match self {
            Self::Origin(expected) => origin == expected.serialized,
            Self::SshLoopback => {
                let Some(host) = headers
                    .get(header::HOST)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<Authority>().ok())
                else {
                    return false;
                };
                let scheme = if native_tls { "https://" } else { "http://" };
                host.host() == "127.0.0.1" && origin.strip_prefix(scheme) == Some(host.as_str())
            }
        }
    }
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_the_configured_browser_origin_even_behind_a_proxy() -> Result<(), &'static str>
    {
        let policy = DesktopAccess::Origin("https://Desktop.Example:443/".parse()?);
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
        assert!(!policy.allows(&headers, false));
        for (origin, allowed) in [
            ("https://desktop.example", true),
            ("http://desktop.example", false),
            ("https://desktop.example:8443", false),
            ("https://other.example", false),
            ("null", false),
        ] {
            headers.insert(header::ORIGIN, origin.parse().unwrap());
            assert_eq!(policy.allows(&headers, false), allowed, "{origin}");
        }
        headers.append(header::ORIGIN, "https://desktop.example".parse().unwrap());
        assert!(!policy.allows(&headers, false));
        Ok(())
    }

    #[test]
    fn rejects_urls_that_are_not_origins() {
        for invalid in [
            "https://example.com/a/..",
            "https://@example.com",
            "https://example.com?",
            "https://example.com#",
            "https:///example.com",
            "file://example.com",
        ] {
            assert!(invalid.parse::<BrowserOrigin>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn ssh_loopback_matches_origin_against_host_header() -> Result<(), &'static str> {
        let policy = DesktopAccess::SshLoopback;
        let mut headers = HeaderMap::new();

        // No Origin header at all → denied.
        assert!(!policy.allows(&headers, false));

        // Host present, origin matches the forwarded host under plain HTTP.
        headers.insert(header::HOST, "127.0.0.1:59001".parse().unwrap());
        headers.insert(header::ORIGIN, "http://127.0.0.1:59001".parse().unwrap());
        assert!(policy.allows(&headers, false));

        // Same headers but the backend is behind native TLS: the origin must
        // now be https, so the http origin is rejected.
        assert!(!policy.allows(&headers, true));
        headers.insert(header::ORIGIN, "https://127.0.0.1:59001".parse().unwrap());
        assert!(policy.allows(&headers, true));

        // A non-loopback Host is never allowed under SshLoopback.
        headers.insert(header::HOST, "10.0.0.5:8080".parse().unwrap());
        headers.insert(header::ORIGIN, "http://10.0.0.5:8080".parse().unwrap());
        assert!(!policy.allows(&headers, false));

        // Missing Host header → denied even with a matching-looking origin.
        headers.remove(header::HOST);
        headers.insert(header::ORIGIN, "http://127.0.0.1:59001".parse().unwrap());
        assert!(!policy.allows(&headers, false));
        Ok(())
    }

    #[test]
    fn browser_origin_classifies_scheme_and_loopback() -> Result<(), &'static str> {
        let https = "https://desktop.example".parse::<BrowserOrigin>()?;
        assert!(https.is_https());
        assert!(!https.is_loopback());

        let http_local = "http://localhost:3000".parse::<BrowserOrigin>()?;
        assert!(!http_local.is_https());
        assert!(http_local.is_loopback());

        let ip_loopback = "http://127.0.0.1:8080".parse::<BrowserOrigin>()?;
        assert!(ip_loopback.is_loopback());

        let v6_loopback = "https://[::1]:8443".parse::<BrowserOrigin>()?;
        assert!(v6_loopback.is_https());
        assert!(v6_loopback.is_loopback());
        Ok(())
    }
}
