//! The HTTP proxy picture and trailer downloads go through, if one is set.
//!
//! These downloads refuse servers with a non-public address. Behind a proxy
//! the connection ends at the proxy, usually on this PC or the local network,
//! so its own address must pass those checks. Nothing else does: image and
//! media URLs are still validated and can't name the proxy themselves, and
//! other names still resolve as before.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::{LazyLock, Mutex};

/// The variables reqwest reads its proxies from.
const VARS: [&str; 6] = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"];

#[derive(Default)]
pub struct Proxies {
    /// Lowercase host (no brackets) and port of each configured proxy.
    endpoints: Vec<(String, u16)>,
    /// Addresses the proxies given by name resolved to.
    resolved: Mutex<HashSet<SocketAddr>>,
}

/// The proxies set in this process's environment.
pub fn configured() -> &'static Proxies {
    static PROXIES: LazyLock<Proxies> = LazyLock::new(|| Proxies::new(VARS.iter().filter_map(|k| std::env::var(k).ok())));
    &PROXIES
}

fn endpoint(value: &str) -> Option<(String, u16)> {
    let value = value.trim();
    // Like reqwest: "host:port" means an HTTP proxy.
    let url = if value.contains("://") { reqwest::Url::parse(value) } else { reqwest::Url::parse(&format!("http://{value}")) }.ok()?;
    let host = url.host_str()?.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    // Never relax the address policy for an actual download server.
    if !matches!(url.scheme(), "http" | "https") || crate::is_trusted_steam_cdn_host(&host) {
        return None;
    }
    Some((host, url.port_or_known_default()?))
}

impl Proxies {
    pub fn new(values: impl IntoIterator<Item = String>) -> Self {
        Self { endpoints: values.into_iter().filter_map(|v| endpoint(&v)).collect(), resolved: Default::default() }
    }

    /// Resolve `host` if it names a proxy; `None` if it doesn't.
    pub fn resolve(&self, host: &str) -> Option<Result<Vec<SocketAddr>, String>> {
        let ports: Vec<u16> = self.endpoints.iter().filter(|(h, _)| h.eq_ignore_ascii_case(host)).map(|(_, p)| *p).collect();
        if ports.is_empty() {
            return None;
        }
        Some((host, 0).to_socket_addrs().map_err(|e| e.to_string()).map(|addrs| {
            let addrs: Vec<SocketAddr> = addrs.collect();
            let mut resolved = self.resolved.lock().unwrap_or_else(|e| e.into_inner());
            resolved.extend(addrs.iter().flat_map(|a| ports.iter().map(|&p| SocketAddr::new(a.ip(), p))));
            addrs
        }))
    }

    /// Whether `host`, from a picture or media URL, is a configured proxy.
    /// Those are refused: its name resolves only to connect to the proxy.
    pub fn is_proxy_host(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.');
        self.endpoints.iter().any(|(h, _)| h.trim_end_matches('.').eq_ignore_ascii_case(host))
    }

    /// Whether a connection to `addr` is one to a configured proxy.
    pub fn contains(&self, addr: SocketAddr) -> bool {
        self.endpoints.iter().any(|(h, p)| *p == addr.port() && h.parse::<IpAddr>().is_ok_and(|ip| ip == addr.ip()))
            || self.resolved.lock().unwrap_or_else(|e| e.into_inner()).contains(&addr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxies(values: &[&str]) -> Proxies {
        Proxies::new(values.iter().map(|v| v.to_string()))
    }

    #[test]
    fn only_the_configured_proxy_address_and_port_pass() {
        let p = proxies(&["http://127.0.0.1:7890", "http://user:pw@[::1]:8080/", "10.0.0.5:3128"]);
        for yes in ["127.0.0.1:7890", "[::1]:8080", "10.0.0.5:3128"] {
            assert!(p.contains(yes.parse().unwrap()), "{yes}");
        }
        for no in ["127.0.0.1:80", "127.0.0.1:443", "127.0.0.2:7890", "10.0.0.5:443", "169.254.169.254:80"] {
            assert!(!p.contains(no.parse().unwrap()), "{no}");
        }
        assert!(!proxies(&[]).contains("127.0.0.1:7890".parse().unwrap()));
    }

    #[test]
    fn a_proxy_given_by_name_passes_once_resolved() {
        let p = proxies(&["http://localhost:7890"]);
        assert!(!p.contains("127.0.0.1:7890".parse().unwrap()));
        let addrs = p.resolve("LOCALHOST").unwrap().unwrap();
        assert!(!addrs.is_empty());
        assert!(p.contains(SocketAddr::new(addrs[0].ip(), 7890)));
        assert!(!p.contains(SocketAddr::new(addrs[0].ip(), 443)));
        assert!(p.resolve("example.com").is_none());
    }

    #[test]
    fn a_proxy_is_no_place_for_pictures() {
        let p = proxies(&["http://Proxy.corp:3128", "http://other.corp.:80"]);
        for yes in ["proxy.corp", "PROXY.corp", "proxy.corp.", "other.corp", "other.corp."] {
            assert!(p.is_proxy_host(yes), "{yes}");
        }
        for no in ["corp", "a.proxy.corp", "cdn.akamai.steamstatic.com"] {
            assert!(!p.is_proxy_host(no), "{no}");
        }
    }

    #[test]
    fn download_servers_and_other_schemes_are_never_proxies() {
        for bad in ["https://cdn.akamai.steamstatic.com:8443", "file:///tmp/proxy", "socks5://127.0.0.1:1080", ""] {
            assert_eq!(endpoint(bad), None, "{bad}");
        }
        assert_eq!(endpoint("proxy:8080"), Some(("proxy".into(), 8080)));
        assert_eq!(endpoint("https://proxy"), Some(("proxy".into(), 443)));
    }
}
