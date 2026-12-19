//! The address rule for streams and catalog redirects: riff does not follow a public source to a
//! loopback, private or link-local address (an internal service or a cloud metadata endpoint).
//!
//! Personal servers the listener configured by URL (Subsonic, Jellyfin) are not subject to it:
//! they never follow redirects and are reached only at the configured address.

use std::error::Error;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use url::{Host, Url};

use crate::CoreError;

const MAX_REDIRECTS: usize = 10;

/// The plain reason a connection was refused.
#[derive(Debug)]
pub(crate) struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("refusing to connect to a loopback, private or link-local address")
    }
}

impl Error for Refused {}

/// Whether `error`, or anything it wraps, is a [`Refused`].
pub(crate) fn was_refused(error: &(dyn Error + 'static)) -> bool {
    let mut next = Some(error);
    while let Some(error) = next {
        if error.is::<Refused>() {
            return true;
        }
        next = error.source();
    }
    false
}

/// Addresses a public source must never lead to: loopback, private, link-local, shared (CGNAT,
/// tailnets), reserved, documentation, benchmarking and multicast ranges, and IPv6 forms that
/// carry an IPv4 address (mapped, compatible, NAT64, 6to4) or tunnel to one (Teredo).
pub(crate) fn is_internal(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => internal_v4(ip),
        IpAddr::V6(ip) => internal_v6(ip),
    }
}

fn internal_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 0                                   // 0.0.0.0/8
        || a == 10                           // private
        || (a == 100 && b & 0xc0 == 64)      // 100.64.0.0/10 shared address space
        || a == 127                          // loopback
        || (a == 169 && b == 254)            // link-local, cloud metadata
        || (a == 172 && b & 0xf0 == 16)      // private
        || (a == 192 && b == 0 && (c == 0 || c == 2)) // 192.0.0.0/24, 192.0.2.0/24
        || (a == 192 && b == 88 && c == 99)  // 192.88.99.0/24 6to4 relay
        || (a == 192 && b == 168)            // private
        || (a == 198 && b & 0xfe == 18)      // 198.18.0.0/15 benchmarking
        || (a == 198 && b == 51 && c == 100) // documentation
        || (a == 203 && b == 0 && c == 113)  // documentation
        || a >= 224 // multicast, reserved, broadcast
}

fn internal_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let embedded = |high: u16, low: u16| {
        let [a, b] = high.to_be_bytes();
        let [c, d] = low.to_be_bytes();
        internal_v4(Ipv4Addr::new(a, b, c, d))
    };
    if ip.is_loopback() || ip.is_unspecified() {
        return true;
    }
    match s {
        // ::/96 IPv4-compatible and ::ffff:0:0/96 IPv4-mapped.
        [0, 0, 0, 0, 0, 0 | 0xffff, high, low] => embedded(high, low),
        // ::ffff:0:0:0/96 IPv4-translated (SIIT).
        [0, 0, 0, 0, 0xffff, 0, high, low] => embedded(high, low),
        // 100::/64 discard-only, 2001:2::/48 benchmarking.
        [0x100, 0, 0, 0, ..] | [0x2001, 2, 0, ..] => true,
        // 64:ff9b::/96 NAT64 carries an IPv4 address; 64:ff9b:1::/48 is local-use.
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] => embedded(high, low),
        [0x64, 0xff9b, 1, ..] => true,
        // 6to4 carries its IPv4 address in bits 16..48.
        [0x2002, high, low, ..] => embedded(high, low),
        // Teredo, and the documentation prefix 2001:db8::/32.
        [0x2001, 0, ..] | [0x2001, 0xdb8, ..] => true,
        [first, ..] => {
            first & 0xfe00 == 0xfc00            // fc00::/7 unique local
                || first & 0xffc0 == 0xfe80     // fe80::/10 link-local
                || first & 0xffc0 == 0xfec0     // fec0::/10 site-local
                || first >> 8 == 0xff // ff00::/8 multicast
        }
    }
}

/// Refuses a URL whose host is an internal address or name. `allow` lists the addresses (with
/// port) that stay reachable; it is empty outside tests. Names that merely resolve to an internal
/// address are caught later, by [`PublicResolver`].
pub(crate) fn check_url(url: &Url, allow: &[SocketAddr]) -> Result<(), Refused> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Refused);
    }
    let internal = match url.host() {
        Some(Host::Ipv4(ip)) => is_internal(ip.into()),
        Some(Host::Ipv6(ip)) => is_internal(ip.into()),
        Some(Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            name == "localhost"
                || [".localhost", ".local", ".internal"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
        }
        None => false,
    };
    let allowed = match (url.host(), url.port_or_known_default()) {
        (Some(Host::Ipv4(ip)), Some(port)) => allow.contains(&SocketAddr::new(ip.into(), port)),
        (Some(Host::Ipv6(ip)), Some(port)) => allow.contains(&SocketAddr::new(ip.into(), port)),
        _ => false,
    };
    if internal && !allowed {
        return Err(Refused);
    }
    Ok(())
}

/// Follows at most ten redirects, and none to an internal address.
pub(crate) fn redirect_policy(allow: Vec<SocketAddr>) -> Policy {
    Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        match check_url(attempt.url(), &allow) {
            Ok(()) => attempt.follow(),
            Err(refused) => attempt.error(refused),
        }
    })
}

/// How names are looked up. A seam so tests need no real DNS.
pub(crate) type Lookup = Arc<dyn Fn(&str) -> std::io::Result<Vec<SocketAddr>> + Send + Sync>;

pub(crate) fn system_lookup() -> Lookup {
    Arc::new(|host| (host, 0).to_socket_addrs().map(Iterator::collect))
}

/// A DNS resolver that never hands out an internal address.
pub(crate) struct PublicResolver {
    lookup: Lookup,
}

impl PublicResolver {
    pub(crate) fn new(lookup: Lookup) -> Self {
        Self { lookup }
    }
}

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let lookup = Arc::clone(&self.lookup);
        Box::pin(async move {
            let found = tokio::task::spawn_blocking(move || lookup(&host)).await??;
            let public: Vec<_> = found
                .into_iter()
                .filter(|addr| !is_internal(addr.ip()))
                .collect();
            if public.is_empty() {
                return Err(Box::new(Refused) as Box<dyn Error + Send + Sync>);
            }
            Ok(Box::new(public.into_iter()) as Addrs)
        })
    }
}

/// Applies the rule to a client builder: refused redirects, and names that resolve to internal
/// addresses. The resolver is always installed: a proxy that is configured but bypassed for a
/// host (`NO_PROXY`, an http/https mismatch) leaves the system resolver in charge, and when a
/// proxy does the resolving the resolver is simply not asked.
pub(crate) fn guard(
    builder: reqwest::ClientBuilder,
    allow: Vec<SocketAddr>,
) -> reqwest::ClientBuilder {
    guard_with(builder, allow, system_lookup())
}

pub(crate) fn guard_with(
    builder: reqwest::ClientBuilder,
    allow: Vec<SocketAddr>,
    lookup: Lookup,
) -> reqwest::ClientBuilder {
    builder
        .redirect(redirect_policy(allow))
        .dns_resolver(Arc::new(PublicResolver::new(lookup)))
}

impl From<Refused> for CoreError {
    fn from(refused: Refused) -> Self {
        CoreError::InvalidTarget(refused.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_addresses_are_recognised() {
        for ip in [
            "127.0.0.1",
            "127.8.8.8",
            "0.0.0.0",
            "0.1.2.3",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.100.100.200",
            "100.127.255.255",
            "192.0.0.1",
            "192.0.2.7",
            "198.18.0.1",
            "198.19.255.255",
            "198.51.100.9",
            "203.0.113.9",
            "224.0.0.1",
            "239.255.255.250",
            "240.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "ff00::",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
            "::ffff:100.64.0.1",
            "::127.0.0.1",
            "::169.254.169.254",
            "::10.0.0.1",
            "::0.0.0.1",
            "64:ff9b::169.254.169.254",
            "64:ff9b::7f00:1",
            "64:ff9b:1::1",
            "64:ff9b:1:ffff::1",
            "2002:7f00:1::",
            "2002:a9fe:a9fe::1",
            "2002:c0a8:101::1",
            "2001::1",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "2001:db8::1",
            "fec0::1",
            "feff::1",
            "100::1",
            "100::ffff",
            "2001:2::1",
            "2001:2:0:ffff::1",
            "::ffff:0:7f00:1",
            "::ffff:0:a9fe:a9fe",
            "192.88.99.1",
            "255.255.255.255",
        ] {
            assert!(is_internal(ip.parse().unwrap()), "{ip} must be refused");
        }
        for ip in [
            "8.8.8.8",
            "1.1.1.1",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "192.169.0.1",
            "192.0.1.1",
            "198.17.255.255",
            "198.20.0.1",
            "223.255.255.255",
            "2001:4860:4860::8888",
            "2606:4700::1111",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:808:808::1",
            "2001:1::1",
        ] {
            assert!(!is_internal(ip.parse().unwrap()), "{ip} must be allowed");
        }
    }

    #[test]
    fn schemes_other_than_http_and_https_are_refused() {
        for url in [
            "file:///etc/passwd",
            "ftp://example.com/a",
            "data:text/plain,hello",
            "gopher://example.com/",
            "ws://example.com/",
        ] {
            assert!(check_url(&Url::parse(url).unwrap(), &[]).is_err(), "{url}");
        }
    }

    #[test]
    fn odd_ipv4_spellings_are_normalised_before_the_check() {
        for url in [
            "http://2130706433/",
            "http://0x7f.1/",
            "http://0x7f000001/",
            "http://017700000001/",
            "http://127.1/",
            "http://2852039166/",
            "http://0xa9.0xfe.0xa9.0xfe/",
            "http://1.1.1.1.localhost./",
            "http://LOCALHOST./",
        ] {
            assert!(check_url(&Url::parse(url).unwrap(), &[]).is_err(), "{url}");
        }
    }

    #[test]
    fn urls_are_checked_by_host_and_the_allow_list_is_exact() {
        let allow = ["127.0.0.1:8000".parse().unwrap()];
        for refused in [
            "http://127.0.0.1:8001/a",
            "http://127.0.0.1/a",
            "http://localhost/a",
            "http://radio.localhost./a",
            "http://[::1]:8000/a",
            "http://[::ffff:169.254.169.254]/a",
            "http://169.254.169.254/latest/meta-data/",
            "http://0.0.0.0:80/a",
            "https://192.168.0.9/a",
        ] {
            assert!(
                check_url(&Url::parse(refused).unwrap(), &allow).is_err(),
                "{refused}"
            );
        }
        for fine in [
            "http://127.0.0.1:8000/a",
            "https://example.com/a",
            "http://8.8.8.8:8000/a",
        ] {
            assert!(
                check_url(&Url::parse(fine).unwrap(), &allow).is_ok(),
                "{fine}"
            );
        }
    }

    #[tokio::test]
    async fn names_that_resolve_to_internal_addresses_are_refused() {
        let error = match PublicResolver::new(system_lookup())
            .resolve("localhost".parse().unwrap())
            .await
        {
            Ok(_) => panic!("localhost resolved for a stream"),
            Err(error) => error,
        };
        assert!(was_refused(error.as_ref()), "{error}");
    }

    /// A proxy that is configured but bypassed for the host (NO_PROXY) leaves the system resolver
    /// in charge: the guard must still stop a name that resolves to an internal address.
    #[tokio::test]
    async fn a_name_resolving_inside_is_refused_even_when_the_proxy_is_bypassed() {
        let inside = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = inside.local_addr().unwrap().port();
        let lookup: Lookup = Arc::new(move |host| {
            assert_eq!(host, "stream.example");
            Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
        });
        let proxy = reqwest::Proxy::all("http://127.0.0.1:9")
            .unwrap()
            .no_proxy(reqwest::NoProxy::from_string("stream.example"));
        let client = guard_with(reqwest::Client::builder().proxy(proxy), Vec::new(), lookup)
            .build()
            .unwrap();
        let error = client
            .get(format!("http://stream.example:{port}/a.wav"))
            .send()
            .await
            .unwrap_err();
        assert!(was_refused(&error), "{error:?}");
        inside.set_nonblocking(true).unwrap();
        assert!(
            inside.accept().is_err(),
            "the internal address was contacted"
        );
    }
}
