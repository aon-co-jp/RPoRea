//! Tomcat の RemoteIpValve / コンテキストパスに相当する層: Apache・nginx・open-web-server の背後で動かすときの
//! 「本当のクライアントIP・スキーム・ホスト・URL接頭辞」の解決。信頼したプロキシ(CIDR)からの転送ヘッダだけを信じる。
//! Equivalent of Tomcat's RemoteIpValve + context path: resolves the real client IP, scheme, host and URL prefix behind
//! Apache, nginx or open-web-server. Forwarding headers are honoured only when the direct peer is a trusted proxy.
use std::net::IpAddr;

/// A trusted proxy network, e.g. `10.0.0.0/8` or `127.0.0.1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cidr {
    net: IpAddr,
    bits: u8,
}

impl Cidr {
    pub fn parse(s: &str) -> Option<Cidr> {
        let (a, b) = match s.split_once('/') {
            Some((a, b)) => (a, Some(b)),
            None => (s, None),
        };
        let net: IpAddr = a.trim().parse().ok()?;
        let max = if net.is_ipv4() { 32 } else { 128 };
        let bits = match b {
            Some(b) => {
                let b = b.trim();
                // Digits only: `u8::from_str` would also accept a leading `+` (`/+8`).
                if b.is_empty() || !b.bytes().all(|c| c.is_ascii_digit()) {
                    return None;
                }
                b.parse::<u8>().ok().filter(|v| *v <= max)?
            }
            None => max,
        };
        // An IPv4-mapped IPv6 network (`::ffff:10.0.0.0/104`) is the same as the plain IPv4 one (`10.0.0.0/8`).
        if let IpAddr::V6(v6) = net {
            if let (Some(v4), true) = (v6.to_ipv4_mapped(), bits >= 96) {
                return Some(Cidr { net: IpAddr::V4(v4), bits: bits - 96 });
            }
        }
        Some(Cidr { net, bits })
    }

    /// Parse a comma-separated list such as `127.0.0.1, 10.0.0.0/8` (for an environment variable).
    /// Blank entries are skipped; the first invalid entry is returned as the error.
    pub fn parse_list(s: &str) -> Result<Vec<Cidr>, String> {
        s.split(',')
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .map(|e| Cidr::parse(e).ok_or_else(|| e.to_string()))
            .collect()
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        fn bits_of(ip: IpAddr) -> u128 {
            match ip {
                IpAddr::V4(v) => u32::from(v) as u128,
                IpAddr::V6(v) => u128::from(v),
            }
        }
        // A dual-stack socket reports an IPv4 peer as `::ffff:a.b.c.d`; treat it as the plain IPv4 address.
        let ip = ip.to_canonical();
        if self.net.is_ipv4() != ip.is_ipv4() {
            return false;
        }
        let width: u32 = if ip.is_ipv4() { 32 } else { 128 };
        let drop = width - self.bits as u32;
        if drop >= 128 {
            return true;
        }
        (bits_of(self.net) >> drop) == (bits_of(ip) >> drop)
    }
}

/// What the application should see as the request origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    pub client_ip: IpAddr,
    pub https: bool,
    pub host: Option<String>,
    /// URL prefix the proxy mounted this app under (no trailing slash), `""` for the root.
    pub prefix: String,
}

fn clean_prefix(p: &str) -> String {
    let t = p.trim().trim_matches('/');
    if t.is_empty() || t.contains("..") || t.contains('\\') || t.chars().any(|c| c.is_control() || c.is_whitespace()) {
        String::new()
    } else {
        format!("/{t}")
    }
}

/// Resolve the origin. `get` returns a header value by lower-case name. `peer` is the directly connected address.
pub fn resolve(peer: IpAddr, get: impl Fn(&str) -> Option<String>, trusted: &[Cidr]) -> Origin {
    let is_trusted = |ip: IpAddr| trusted.iter().any(|c| c.contains(ip));
    if !is_trusted(peer) {
        return Origin { client_ip: peer, https: false, host: get("host"), prefix: String::new() };
    }
    // X-Forwarded-For: walk from the right, skipping trusted proxies; the first untrusted hop is the client.
    let mut client = peer;
    if let Some(xff) = get("x-forwarded-for") {
        for part in xff.split(',').rev() {
            match part.trim().parse::<IpAddr>() {
                Ok(ip) => {
                    client = ip;
                    if !is_trusted(ip) {
                        break;
                    }
                }
                Err(_) => break, // garbage: stop, keep the last good hop
            }
        }
    }
    let https = match get("x-forwarded-proto") {
        Some(p) => p.split(',').next().map(|v| v.trim().eq_ignore_ascii_case("https")).unwrap_or(false),
        None => false,
    };
    let host = get("x-forwarded-host").and_then(|h| h.split(',').next().map(|v| v.trim().to_string())).filter(|h| !h.is_empty()).or_else(|| get("host"));
    let prefix = get("x-forwarded-prefix").map(|p| clean_prefix(&p)).unwrap_or_default();
    Origin { client_ip: client, https, host, prefix }
}

/// Remove the mount prefix from a request path (the proxy may or may not have stripped it already).
pub fn strip_prefix<'a>(path: &'a str, prefix: &str) -> &'a str {
    if prefix.is_empty() {
        return path;
    }
    match path.strip_prefix(prefix) {
        Some("") => "/",
        Some(rest) if rest.starts_with('/') => rest,
        _ => path,
    }
}

/// Environment variable read by [`crate::start`]: comma-separated trusted proxies (for example `127.0.0.1, 10.0.0.0/8`).
pub const TRUSTED_ENV: &str = "RPOREA_TRUSTED_PROXIES";

/// Headers the middleware rewrites. Applications read these instead of raw `X-Forwarded-*`.
pub const CLIENT_IP_HEADER: &str = "x-rporea-client-ip";
pub const PROTO_HEADER: &str = "x-rporea-proto";
pub const PREFIX_HEADER: &str = "x-rporea-prefix";

const FORWARDED: [&str; 5] = ["x-forwarded-for", "x-forwarded-proto", "x-forwarded-host", "x-forwarded-prefix", "forwarded"];

/// Join every line of a repeated header with ", " (RFC 9110: repeated lines equal one comma-joined line).
/// Reading only the first line would let a client-sent line hide the one a proxy appended.
fn joined_header(h: &hyper::HeaderMap, name: &str) -> Option<String> {
    let mut it = h.get_all(name).iter().filter_map(|v| v.to_str().ok()).peekable();
    it.peek()?;
    Some(it.collect::<Vec<_>>().join(", "))
}

/// Rewrite one request in place: resolve the origin from the TCP peer (`PeerAddr`) and trusted proxies,
/// store it as an extension, set `x-rporea-*` headers, and drop every `X-Forwarded-*` header so
/// a client can never spoof them past this point. The resolved host replaces `Host`.
pub fn apply(req: &mut crate::poem::Request, trusted: &[Cidr]) -> Origin {
    use hyper::header::{HeaderName, HeaderValue};
    let peer = req
        .extensions()
        .get::<crate::poem::hyper_compat::PeerAddr>()
        .map(|p| p.0.ip())
        .unwrap_or(IpAddr::from([0, 0, 0, 0]));
    let headers = req.headers().clone();
    let origin = resolve(peer, |k| joined_header(&headers, k), trusted);
    let h = req.headers_mut();
    // Drop every X-Forwarded-* (Apache also adds X-Forwarded-Server), Forwarded, and our own x-rporea-*.
    let drop: Vec<HeaderName> = h
        .keys()
        .filter(|k| {
            let k = k.as_str();
            k.starts_with("x-forwarded-") || FORWARDED.contains(&k) || k.starts_with("x-rporea-")
        })
        .cloned()
        .collect();
    for name in drop {
        h.remove(name);
    }
    let set = |h: &mut hyper::HeaderMap, k: &'static str, v: &str| {
        if let Ok(v) = HeaderValue::from_str(v) {
            h.insert(HeaderName::from_static(k), v);
        }
    };
    set(h, CLIENT_IP_HEADER, &origin.client_ip.to_canonical().to_string());
    set(h, PROTO_HEADER, if origin.https { "https" } else { "http" });
    if !origin.prefix.is_empty() {
        set(h, PREFIX_HEADER, &origin.prefix);
    }
    if let Some(host) = &origin.host {
        set(h, "host", host);
    }
    req.extensions_mut().insert(origin.clone());
    origin
}

/// Middleware (`Handler -> Handler`) for `Route::with`: runs [`apply`] on every request.
pub fn layer(trusted: std::sync::Arc<Vec<Cidr>>) -> impl Fn(crate::poem::Handler) -> crate::poem::Handler {
    move |inner: crate::poem::Handler| {
        let trusted = trusted.clone();
        std::sync::Arc::new(move |mut req: crate::poem::Request, params| {
            apply(&mut req, &trusted);
            inner(req, params)
        }) as crate::poem::Handler
    }
}

/// Read [`TRUSTED_ENV`]. Unset or blank means "no trusted proxy" (every peer is a client).
pub fn trusted_from_env() -> Result<Vec<Cidr>, String> {
    match std::env::var(TRUSTED_ENV) {
        Ok(v) => Cidr::parse_list(&v),
        Err(_) => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn hdr(v: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        move |k| m.get(k).cloned()
    }
    fn t() -> Vec<Cidr> {
        vec![Cidr::parse("127.0.0.1").unwrap(), Cidr::parse("10.0.0.0/8").unwrap()]
    }

    #[test]
    fn cidr_prefix_length_must_be_plain_digits() {
        assert!(Cidr::parse("10.0.0.0/+8").is_none());
        assert!(Cidr::parse("10.0.0.0/8x").is_none());
        assert!(Cidr::parse("10.0.0.0/ 8 ").is_some());
        assert!(Cidr::parse("10.0.0.0/08").is_some());
    }

    #[test]
    fn cidr_matching() {
        let c = Cidr::parse("10.0.0.0/8").unwrap();
        assert!(c.contains("10.9.8.7".parse().unwrap()));
        assert!(!c.contains("11.0.0.1".parse().unwrap()));
        assert!(!c.contains("::1".parse().unwrap()));
        assert!(Cidr::parse("::1/128").unwrap().contains("::1".parse().unwrap()));
        assert!(Cidr::parse("0.0.0.0/0").unwrap().contains("8.8.8.8".parse().unwrap()));
        assert!(Cidr::parse("10.0.0.0/33").is_none());
    }

    #[test]
    fn untrusted_peer_cannot_spoof() {
        let o = resolve("203.0.113.5".parse().unwrap(), hdr(&[("x-forwarded-for", "1.2.3.4"), ("x-forwarded-proto", "https"), ("x-forwarded-prefix", "/evil"), ("host", "a.example")]), &t());
        assert_eq!(o.client_ip.to_string(), "203.0.113.5");
        assert!(!o.https);
        assert_eq!(o.prefix, "");
        assert_eq!(o.host.as_deref(), Some("a.example"));
    }

    #[test]
    fn trusted_proxy_chain() {
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-for", "9.9.9.9, 198.51.100.7, 10.1.1.1"), ("x-forwarded-proto", "https"), ("x-forwarded-host", "site.example"), ("x-forwarded-prefix", "/app/")]), &t());
        assert_eq!(o.client_ip.to_string(), "198.51.100.7"); // the spoofed 9.9.9.9 is to the left of the first untrusted hop
        assert!(o.https);
        assert_eq!(o.host.as_deref(), Some("site.example"));
        assert_eq!(o.prefix, "/app");
    }

    #[test]
    fn garbage_headers_are_safe() {
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-for", "not-an-ip"), ("x-forwarded-prefix", "/../etc")]), &t());
        assert_eq!(o.client_ip.to_string(), "127.0.0.1");
        assert_eq!(o.prefix, "");
    }

    #[test]
    fn prefix_stripping() {
        assert_eq!(strip_prefix("/app/x/y", "/app"), "/x/y");
        assert_eq!(strip_prefix("/app", "/app"), "/");
        assert_eq!(strip_prefix("/apple/x", "/app"), "/apple/x");
        assert_eq!(strip_prefix("/x", ""), "/x");
    }

    #[test]
    fn edge_cases_ipv6_all_trusted_and_proto_list() {
        // IPv6 client behind a trusted IPv4 proxy
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-for", "2001:db8::1"), ("x-forwarded-proto", "https, http")]), &t());
        assert_eq!(o.client_ip.to_string(), "2001:db8::1");
        assert!(o.https); // the first value of the list wins
        // every hop trusted: the leftmost entry is the client
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-for", "10.1.1.1, 10.2.2.2")]), &t());
        assert_eq!(o.client_ip.to_string(), "10.1.1.1");
        // plain http, and no forwarded host falls back to Host
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-proto", "http"), ("host", "h.example")]), &t());
        assert!(!o.https);
        assert_eq!(o.host.as_deref(), Some("h.example"));
        // empty forwarded host is ignored
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-host", " "), ("host", "h.example")]), &t());
        assert_eq!(o.host.as_deref(), Some("h.example"));
    }

    #[test]
    fn cidr_parse_and_prefix_edge_cases() {
        // IPv6 prefix match and mismatch
        let c = Cidr::parse("2001:db8::/32").unwrap();
        assert!(c.contains("2001:db8:1::5".parse().unwrap()));
        assert!(!c.contains("2001:db9::1".parse().unwrap()));
        // a /0 of one family does not cover the other family
        assert!(!Cidr::parse("0.0.0.0/0").unwrap().contains("::1".parse().unwrap()));
        // garbage and out-of-range lengths are rejected
        for bad in ["", "abc", "10.0.0.0/x", "::1/129", "10.0.0.0/-1"] {
            assert!(Cidr::parse(bad).is_none(), "{bad:?}");
        }
        // surrounding spaces are tolerated
        assert!(Cidr::parse(" 10.0.0.0 / 8 ").is_some());
        // strip_prefix keeps a path that only shares the prefix text, and handles a trailing slash
        assert_eq!(strip_prefix("/app/", "/app"), "/");
        assert_eq!(strip_prefix("/ap", "/app"), "/ap");
    }

    #[test]
    fn unsafe_prefixes_are_dropped() {
        for bad in ["/a b", "/a\\b", "/a/../b", "/a\tb"] {
            let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-prefix", bad)]), &t());
            assert_eq!(o.prefix, "", "{bad:?}");
        }
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-prefix", "/")]), &t());
        assert_eq!(o.prefix, "");
    }

    #[test]
    fn untrusted_peer_ignores_all_forwarded_headers_and_chain_stops_at_first_untrusted() {
        // untrusted peer: https/host/prefix headers are all ignored
        let o = resolve(
            "203.0.113.5".parse().unwrap(),
            hdr(&[("x-forwarded-proto", "https"), ("x-forwarded-host", "evil.example"), ("x-forwarded-prefix", "/x"), ("host", "real.example")]),
            &t(),
        );
        assert_eq!((o.https, o.host.as_deref(), o.prefix.as_str()), (false, Some("real.example"), ""));
        // trusted peer: XFF is walked from the right and stops at the first untrusted hop
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-for", "9.9.9.9, 198.51.100.7, 10.1.1.1")]), &t());
        assert_eq!(o.client_ip, "198.51.100.7".parse::<IpAddr>().unwrap());
        // proto is case-insensitive, and a nested prefix is kept
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-proto", "HTTPS"), ("x-forwarded-prefix", "/a/b/")]), &t());
        assert!(o.https);
        assert_eq!(o.prefix, "/a/b");
    }

    #[test]
    fn trusted_peer_without_headers_and_garbage_hop() {
        // no forwarded headers: the peer itself is the client, http, Host kept, no prefix
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("host", "h.example")]), &t());
        assert_eq!((o.client_ip, o.https, o.host.as_deref(), o.prefix.as_str()), ("127.0.0.1".parse::<IpAddr>().unwrap(), false, Some("h.example"), ""));
        // a garbage hop to the left of a good untrusted hop is never reached
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-for", "not-an-ip, 198.51.100.7")]), &t());
        assert_eq!(o.client_ip, "198.51.100.7".parse::<IpAddr>().unwrap());
        // a garbage hop right next to the proxy: keep the peer (last good hop)
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-for", "198.51.100.7, garbage")]), &t());
        assert_eq!(o.client_ip, "127.0.0.1".parse::<IpAddr>().unwrap());
        // strip_prefix must not cut inside a path segment
        assert_eq!(strip_prefix("/abc/x", "/a"), "/abc/x");
    }

    #[test]
    fn multi_hop_chain_and_host_list() {
        // trusted intermediate proxies on the right are skipped; the first untrusted hop is the client
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-for", "203.0.113.9, 198.51.100.7, 10.1.1.1, 10.2.2.2")]), &t());
        assert_eq!(o.client_ip, "198.51.100.7".parse::<IpAddr>().unwrap());
        // X-Forwarded-Host with several values uses the first one
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-host", "a.example, b.example"), ("host", "inner")]), &t());
        assert_eq!(o.host.as_deref(), Some("a.example"));
        // path equal to the prefix becomes the root
        assert_eq!(strip_prefix("/app", "/app"), "/");
        assert_eq!(strip_prefix("/app/x", "/app"), "/x");
    }

    #[test]
    fn ipv4_mapped_ipv6_peer_matches_ipv4_cidr() {
        let c = Cidr::parse("127.0.0.1").unwrap();
        assert!(c.contains("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!c.contains("::ffff:127.0.0.2".parse().unwrap()));
        let o = resolve("::ffff:10.1.2.3".parse().unwrap(), hdr(&[("x-forwarded-for", "198.51.100.7"), ("x-forwarded-proto", "https")]), &t());
        assert_eq!(o.client_ip, "198.51.100.7".parse::<IpAddr>().unwrap());
        assert!(o.https);
    }

    #[test]
    fn mapped_hop_in_forwarded_for_and_plain_http_proto() {
        // a trusted hop written as IPv4-mapped IPv6 is skipped; the next one left is the client
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-for", "198.51.100.9, ::ffff:10.0.0.5"), ("x-forwarded-proto", "http")]), &t());
        assert_eq!(o.client_ip, "198.51.100.9".parse::<IpAddr>().unwrap());
        assert!(!o.https);
        // an empty X-Forwarded-For keeps the peer as the client
        let o = resolve("10.1.1.1".parse().unwrap(), hdr(&[("x-forwarded-for", "")]), &t());
        assert_eq!(o.client_ip, "10.1.1.1".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn empty_trust_list_and_blank_forwarded_values() {
        let h = hdr(&[("x-forwarded-for", "9.9.9.9"), ("x-forwarded-proto", "https"), ("host", "h.example")]);
        // with no trusted proxies, even a loopback peer is treated as an ordinary client
        let o = resolve("127.0.0.1".parse().unwrap(), &h, &[]);
        assert_eq!(o.client_ip, "127.0.0.1".parse::<IpAddr>().unwrap());
        assert!(!o.https);
        assert_eq!(o.host.as_deref(), Some("h.example"));
        // a blank X-Forwarded-Host falls back to Host; a blank prefix stays empty
        let h2 = hdr(&[("x-forwarded-host", "  "), ("host", "h.example"), ("x-forwarded-prefix", " / ")]);
        let o2 = resolve("127.0.0.1".parse().unwrap(), &h2, &t());
        assert_eq!(o2.host.as_deref(), Some("h.example"));
        assert_eq!(o2.prefix, "");
    }

    #[test]
    fn cidr_host_bits_and_strip_prefix_boundaries() {
        assert!(Cidr::parse("10.0.0.0/33").is_none());
        let host = Cidr::parse("10.1.2.3/32").unwrap();
        assert!(host.contains("10.1.2.3".parse().unwrap()));
        assert!(!host.contains("10.1.2.4".parse().unwrap()));
        let all6 = Cidr::parse("::/0").unwrap();
        assert!(all6.contains("2001:db8::1".parse().unwrap()));
        assert_eq!(strip_prefix("", "/app"), "");
        assert_eq!(strip_prefix("/app", "/app"), "/");
        assert_eq!(strip_prefix("/app/", "/app"), "/");
        assert_eq!(strip_prefix("/application", "/app"), "/application");
    }

    #[test]
    fn missing_host_and_bracketed_ipv6_hop() {
        // No Host and no X-Forwarded-Host at all: host stays None.
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[]), &t());
        assert_eq!(o.host, None);
        // A bracketed IPv6 literal is not a bare address: treated as garbage, the peer is kept.
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-for", "[2001:db8::1]")]), &t());
        assert_eq!(o.client_ip, "127.0.0.1".parse::<std::net::IpAddr>().unwrap());
    }

    #[test]
    fn trailing_comma_and_repeated_slash_prefix() {
        let peer: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        // A trailing comma yields an empty last hop: garbage, so the peer is kept (never trust a half-formed list).
        let o = resolve(peer, hdr(&[("x-forwarded-for", "203.0.113.9,")]), &t());
        assert_eq!(o.client_ip, peer);
        // Surrounding spaces around a good hop are fine.
        let o = resolve(peer, hdr(&[("x-forwarded-for", "  203.0.113.9  ")]), &t());
        assert_eq!(o.client_ip, "203.0.113.9".parse::<std::net::IpAddr>().unwrap());
        // Outer repeated slashes collapse to one leading slash; inner ones are kept as given.
        let o = resolve(peer, hdr(&[("x-forwarded-prefix", "//app//")]), &t());
        assert_eq!(o.prefix, "/app");
    }

    #[test]
    fn host_port_is_kept_and_forwarded_host_wins() {
        let peer: std::net::IpAddr = "10.1.2.3".parse().unwrap();
        // A port in X-Forwarded-Host is kept verbatim and wins over Host.
        let o = resolve(peer, hdr(&[("host", "internal:8080"), ("x-forwarded-host", "example.com:8443")]), &t());
        assert_eq!(o.host.as_deref(), Some("example.com:8443"));
        // Without X-Forwarded-Host, Host (with port) is used.
        let o = resolve(peer, hdr(&[("host", "internal:8080")]), &t());
        assert_eq!(o.host.as_deref(), Some("internal:8080"));
        // An untrusted peer never gets the forwarded host.
        let o = resolve("203.0.113.5".parse().unwrap(), hdr(&[("host", "a"), ("x-forwarded-host", "evil")]), &t());
        assert_eq!(o.host.as_deref(), Some("a"));
    }

    #[test]
    fn untrusted_peer_never_gets_https_or_prefix_and_empty_proto_is_http() {
        let bad: std::net::IpAddr = "203.0.113.5".parse().unwrap();
        // An untrusted peer cannot claim https or a mount prefix.
        let o = resolve(bad, hdr(&[("x-forwarded-proto", "https"), ("x-forwarded-prefix", "/app")]), &t());
        assert!(!o.https);
        assert_eq!(o.prefix, "");
        // A trusted proxy with an empty X-Forwarded-Proto is plain http.
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-proto", "")]), &t());
        assert!(!o.https);
    }

    #[test]
    fn proto_uses_first_value_and_only_https_counts() {
        let peer: std::net::IpAddr = "10.1.2.3".parse().unwrap();
        // The first value wins: "http, https" is not https.
        assert!(!resolve(peer, hdr(&[("x-forwarded-proto", "http, https")]), &t()).https);
        // Surrounding spaces are tolerated and case is ignored.
        assert!(resolve(peer, hdr(&[("x-forwarded-proto", "  HtTpS ")]), &t()).https);
        // Other schemes (wss, empty) never count as https.
        assert!(!resolve(peer, hdr(&[("x-forwarded-proto", "wss")]), &t()).https);
        assert!(!resolve(peer, hdr(&[("x-forwarded-proto", "")]), &t()).https);
    }

    #[test]
    fn ipv6_cidr_boundary_and_single_dot_prefix() {
        let c = Cidr::parse("2001:db8::/64").unwrap();
        assert!(c.contains("2001:db8::1".parse().unwrap()));
        assert!(c.contains("2001:db8:0:0:ffff:ffff:ffff:ffff".parse().unwrap()));
        assert!(!c.contains("2001:db8:0:1::1".parse().unwrap()));
        // An IPv6 trusted proxy yields an IPv6 client from X-Forwarded-For.
        let trusted = vec![c];
        let peer: std::net::IpAddr = "2001:db8::5".parse().unwrap();
        let o = resolve(peer, hdr(&[("x-forwarded-for", "2001:db9::7, 2001:db8::9")]), &trusted);
        assert_eq!(o.client_ip, "2001:db9::7".parse::<std::net::IpAddr>().unwrap());
        // A single dot in a prefix is fine; only ".." is rejected.
        let o = resolve(peer, hdr(&[("x-forwarded-prefix", "/app.v1/")]), &trusted);
        assert_eq!(o.prefix, "/app.v1");
    }

    #[test]
    fn prefix_lists_with_spaces_are_dropped_and_cidr_tolerates_inner_spaces() {
        // A comma list with a space is not a single safe prefix: it is dropped, not guessed.
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-prefix", "/a, /b")]), &t());
        assert_eq!(o.prefix, "");
        // Letter case in a prefix is kept as sent.
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-prefix", "/App")]), &t());
        assert_eq!(o.prefix, "/App");
        // Spaces around the slash and around the parts are tolerated; a blank string is not a CIDR.
        let c = Cidr::parse(" 10.0.0.0 / 8 ").unwrap();
        assert!(c.contains("10.200.0.1".parse().unwrap()));
        assert!(Cidr::parse("   ").is_none());
        assert!(Cidr::parse("10.0.0.0/").is_none());
    }

    #[test]
    fn forged_left_entry_is_ignored_and_mapped_client_is_kept() {
        let trusted = t();
        let peer: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        // A client-supplied entry on the left of the real client must not win.
        let o = resolve(peer, hdr(&[("x-forwarded-for", "9.9.9.9, 1.2.3.4")]), &trusted);
        assert_eq!(o.client_ip, "1.2.3.4".parse::<std::net::IpAddr>().unwrap());
        // An untrusted IPv4-mapped IPv6 client is returned as sent.
        let o = resolve(peer, hdr(&[("x-forwarded-for", "::ffff:203.0.113.7")]), &trusted);
        assert_eq!(o.client_ip, "::ffff:203.0.113.7".parse::<std::net::IpAddr>().unwrap());
    }

    #[test]
    fn ipv4_mapped_cidr_is_normalised_to_ipv4() {
        let c = Cidr::parse("::ffff:10.0.0.0/104").unwrap();
        assert!(c.contains("10.1.2.3".parse().unwrap()));
        assert!(c.contains("::ffff:10.9.9.9".parse().unwrap()));
        assert!(!c.contains("11.0.0.1".parse().unwrap()));
        // a wider IPv6 prefix that merely starts with the mapped range is left alone
        assert!(Cidr::parse("::ffff:10.0.0.0/64").unwrap().contains("::1".parse().unwrap()));
    }

    #[test]
    fn ipv4_mapped_cidr_96_and_128_boundaries() {
        // /96 on the mapped range means "every IPv4 address".
        let all = Cidr::parse("::ffff:0.0.0.0/96").unwrap();
        assert!(all.contains("203.0.113.7".parse().unwrap()));
        assert!(!all.contains("2001:db8::1".parse().unwrap()));
        // /128 is a single IPv4 host.
        let one = Cidr::parse("::ffff:10.0.0.5/128").unwrap();
        assert!(one.contains("10.0.0.5".parse().unwrap()));
        assert!(!one.contains("10.0.0.6".parse().unwrap()));
    }

    #[test]
    fn xff_entry_with_port_or_zone_is_garbage_and_keeps_peer() {
        let trusted = vec![Cidr::parse("127.0.0.1").unwrap()];
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        for bad in ["1.2.3.4:5678", "fe80::1%eth0", "unknown", "  "] {
            let get = |k: &str| (k == "x-forwarded-for").then(|| bad.to_string());
            let o = resolve(peer, get, &trusted);
            assert_eq!(o.client_ip, peer, "{bad:?} must not be accepted");
        }
        // a good hop on the left of a bad one is never reached
        let get = |k: &str| (k == "x-forwarded-for").then(|| "9.9.9.9, 1.2.3.4:80".to_string());
        assert_eq!(resolve(peer, get, &trusted).client_ip, peer);
    }

    #[test]
    fn dual_stack_mapped_peer_is_trusted_end_to_end() {
        // A dual-stack listener reports the loopback peer as ::ffff:127.0.0.1; it must still count as trusted.
        let o = resolve("::ffff:127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-for", "198.51.100.9"), ("x-forwarded-proto", "https")]), &t());
        assert_eq!(o.client_ip.to_string(), "198.51.100.9");
        assert!(o.https);
        // an unrelated mapped peer is not trusted, so the headers are ignored
        let o = resolve("::ffff:203.0.113.1".parse().unwrap(), hdr(&[("x-forwarded-for", "1.2.3.4")]), &t());
        assert_eq!(o.client_ip.to_string(), "::ffff:203.0.113.1");
    }

    #[test]
    fn ipv6_case_and_compression_forms_and_zero_prefix_cidr() {
        // uppercase / expanded IPv6 literals in X-Forwarded-For parse to the same address
        let trusted = vec![Cidr::parse("::1").unwrap()];
        let peer: IpAddr = "::1".parse().unwrap();
        let o = resolve(peer, hdr(&[("x-forwarded-for", "2001:0DB8:0000:0000:0000:0000:0000:0001")]), &trusted);
        assert_eq!(o.client_ip, "2001:db8::1".parse::<IpAddr>().unwrap());
        // a /0 IPv4 network trusts every IPv4 peer but still no IPv6 peer
        let all4 = Cidr::parse("0.0.0.0/0").unwrap();
        assert!(all4.contains("203.0.113.9".parse().unwrap()));
        assert!(!all4.contains("2001:db8::1".parse().unwrap()));
        // the loopback /128 matches only itself
        assert!(trusted[0].contains(peer));
        assert!(!trusted[0].contains("::2".parse().unwrap()));
    }

    #[test]
    fn short_mapped_cidr_stays_ipv6_and_does_not_match_ipv4() {
        // /64 is shorter than the 96-bit mapped prefix, so it is a plain IPv6 range.
        let c = Cidr::parse("::ffff:10.0.0.0/64").unwrap();
        assert!(!c.contains("10.0.0.5".parse().unwrap()));
        assert!(!c.contains("::ffff:10.0.0.5".parse().unwrap()));
        assert!(c.contains("::1".parse().unwrap()));
        assert!(c.contains("0:0:0:0:1:2:3:4".parse().unwrap()));
        assert!(!c.contains("0:0:0:1::".parse().unwrap()));
    }

    #[test]
    fn non_ascii_prefix_is_kept_but_wide_space_and_nul_are_dropped() {
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        let prefix = |v: &str| resolve(peer, hdr(&[("x-forwarded-prefix", v)]), &t()).prefix;
        // A non-ASCII path segment is a legitimate mount point.
        assert_eq!(prefix("/アプリ/"), "/アプリ");
        // A full-width space (U+3000) counts as whitespace, and NUL as a control character: both are dropped.
        assert_eq!(prefix("/a\u{3000}b"), "");
        assert_eq!(prefix("/a\u{0}b"), "");
    }

    #[test]
    fn strip_prefix_leaves_query_and_percent_encoded_prefix_alone() {
        // A query string right after the prefix is not a path boundary, so nothing is stripped.
        assert_eq!(strip_prefix("/app?x=1", "/app"), "/app?x=1");
        assert_eq!(strip_prefix("/app/?x=1", "/app"), "/?x=1");
        // The prefix is compared literally: a percent-encoded `..` is not decoded, so it stays an ordinary segment.
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        let o = resolve(peer, hdr(&[("x-forwarded-prefix", "/%2e%2e")]), &t());
        assert_eq!(o.prefix, "/%2e%2e");
        assert_eq!(strip_prefix("/%2e%2e/x", &o.prefix), "/x");
    }

    #[test]
    fn mixed_family_chain_and_tab_separators() {
        let trusted = vec![Cidr::parse("2001:db8::/32").unwrap(), Cidr::parse("10.0.0.0/8").unwrap()];
        let peer: IpAddr = "2001:db8::1".parse().unwrap();
        // IPv6 trusted peer, an IPv4 trusted relay, then the real IPv4 client; tabs around entries are tolerated.
        let o = resolve(peer, hdr(&[("x-forwarded-for", "1.2.3.4\t,\t10.1.1.1")]), &trusted);
        assert_eq!(o.client_ip, "1.2.3.4".parse::<IpAddr>().unwrap());
        // A trusted IPv6 relay in the chain is skipped just like an IPv4 one.
        let o = resolve(peer, hdr(&[("x-forwarded-for", "203.0.113.9, 2001:db8::2")]), &trusted);
        assert_eq!(o.client_ip, "203.0.113.9".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn parse_list_reads_commas_skips_blanks_and_reports_first_bad_entry() {
        let l = Cidr::parse_list(" 127.0.0.1 , 10.0.0.0/8,, ::1 ").unwrap();
        assert_eq!(l.len(), 3);
        assert!(l[1].contains("10.9.9.9".parse().unwrap()));
        assert!(Cidr::parse_list("").unwrap().is_empty());
        assert_eq!(Cidr::parse_list("10.0.0.0/8, nope, 1.1.1.1/99"), Err("nope".to_string()));
    }

    #[test]
    fn parse_list_rejects_other_separators_and_keeps_duplicates() {
        // Only commas separate entries; a semicolon or space-only separation is one invalid entry.
        assert_eq!(Cidr::parse_list("10.0.0.0/8;127.0.0.1"), Err("10.0.0.0/8;127.0.0.1".to_string()));
        assert_eq!(Cidr::parse_list("10.0.0.1 127.0.0.1"), Err("10.0.0.1 127.0.0.1".to_string()));
        // Duplicates are kept as given and still behave the same.
        let l = Cidr::parse_list("10.0.0.0/8,10.0.0.0/8").unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[0], l[1]);
        assert_eq!(TRUSTED_ENV, "RPOREA_TRUSTED_PROXIES");
    }

    #[test]
    fn trusted_from_env_reads_unset_blank_valid_and_invalid_values() {
        // This is the only test that touches the variable, so it cannot race with the others.
        std::env::remove_var(TRUSTED_ENV);
        assert!(trusted_from_env().unwrap().is_empty());
        std::env::set_var(TRUSTED_ENV, "   ");
        assert!(trusted_from_env().unwrap().is_empty());
        std::env::set_var(TRUSTED_ENV, "127.0.0.1, 10.0.0.0/8");
        let l = trusted_from_env().unwrap();
        assert_eq!(l.len(), 2);
        assert!(l[1].contains("10.2.3.4".parse().unwrap()));
        std::env::set_var(TRUSTED_ENV, "10.0.0.0/8, nope");
        assert_eq!(trusted_from_env(), Err("nope".to_string()));
        std::env::remove_var(TRUSTED_ENV);
    }

    #[test]
    fn rfc7239_forwarded_header_is_not_trusted_for_origin() {
        // Only the X-Forwarded-* family is read; a standard `Forwarded` header changes nothing,
        // even from a trusted proxy (the middleware strips it before the app sees it).
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        let o = resolve(peer, hdr(&[("forwarded", "for=9.9.9.9;proto=https;host=evil.example"), ("host", "app.example")]), &t());
        assert_eq!(o.client_ip, peer);
        assert!(!o.https);
        assert_eq!(o.host.as_deref(), Some("app.example"));
        assert_eq!(o.prefix, "");
    }

    #[test]
    fn forwarded_host_is_trimmed_and_slash_only_prefix_is_empty() {
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        let o = resolve(peer, hdr(&[("x-forwarded-host", "  app.example , other.example"), ("x-forwarded-prefix", "///")]), &t());
        assert_eq!(o.host.as_deref(), Some("app.example"));
        assert_eq!(o.prefix, "");
        // Spaces around a good prefix are trimmed.
        let o = resolve(peer, hdr(&[("x-forwarded-prefix", " /app ")]), &t());
        assert_eq!(o.prefix, "/app");
    }

    #[test]
    fn single_trusted_xff_entry_and_leading_comma_list() {
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        // The only hop is itself a trusted proxy: nothing untrusted to pick, so that hop is the client.
        let o = resolve(peer, hdr(&[("x-forwarded-for", "10.1.2.3")]), &t());
        assert_eq!(o.client_ip, "10.1.2.3".parse::<IpAddr>().unwrap());
        // A leading empty entry (", 9.9.9.9") does not hide the real client on its right.
        let o = resolve(peer, hdr(&[("x-forwarded-for", ", 9.9.9.9")]), &t());
        assert_eq!(o.client_ip, "9.9.9.9".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn cidr_with_host_bits_set_still_matches_the_whole_network() {
        // "10.1.2.3/8" is written with host bits; it must still cover all of 10.0.0.0/8 and nothing else.
        let c = Cidr::parse("10.1.2.3/8").unwrap();
        assert!(c.contains("10.9.9.9".parse().unwrap()));
        assert!(c.contains("10.0.0.0".parse().unwrap()));
        assert!(!c.contains("11.0.0.1".parse().unwrap()));
        let c6 = Cidr::parse("2001:db8::ffff/32").unwrap();
        assert!(c6.contains("2001:db8:1::1".parse().unwrap()));
        assert!(!c6.contains("2001:db9::1".parse().unwrap()));
    }

    #[test]
    fn root_prefix_slash_is_empty_and_strip_prefix_with_empty_prefix_is_identity() {
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        // "/" is the root mount: it resolves to no prefix at all.
        let o = resolve(peer, hdr(&[("x-forwarded-prefix", "/")]), &t());
        assert_eq!(o.prefix, "");
        // An empty prefix leaves every path untouched, including "/" and a path with a query.
        assert_eq!(strip_prefix("/", ""), "/");
        assert_eq!(strip_prefix("/a/b?x=1", ""), "/a/b?x=1");
    }

    #[test]
    fn strip_prefix_ignores_unrelated_paths_and_handles_nested_prefix_and_root() {
        // A path that does not start with the prefix is returned unchanged.
        assert_eq!(strip_prefix("/other/x", "/app"), "/other/x");
        assert_eq!(strip_prefix("/", "/app"), "/");
        // A nested prefix is stripped as a whole, and only at a segment boundary.
        assert_eq!(strip_prefix("/a/b/c", "/a/b"), "/c");
        assert_eq!(strip_prefix("/a/b", "/a/b"), "/");
        assert_eq!(strip_prefix("/a/bc", "/a/b"), "/a/bc");
        // Stripping twice does not eat a second, identical segment by accident.
        assert_eq!(strip_prefix(strip_prefix("/app/app/x", "/app"), "/app"), "/x");
    }

    #[test]
    fn prefix_with_inner_space_backslash_newline_or_double_dot_is_dropped() {
        let go = |p: &str| resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-prefix", p)]), &t()).prefix;
        assert_eq!(go("/a b"), "");
        assert_eq!(go("/a\\b"), "");
        assert_eq!(go("/a\nb"), "");
        assert_eq!(go("/a..b"), "");
        assert_eq!(go("/a.b"), "/a.b");
    }
    #[test]
    fn xff_with_ipv4_and_ipv6_clients_and_untrusted_peer_keeps_own_host() {
        // Untrusted peer: its own Host is kept, forwarded values are ignored.
        let o = resolve("203.0.113.9".parse().unwrap(), hdr(&[("host", "a.example"), ("x-forwarded-host", "evil.example"), ("x-forwarded-for", "1.1.1.1")]), &t());
        assert_eq!(o.host.as_deref(), Some("a.example"));
        assert_eq!(o.client_ip, "203.0.113.9".parse::<IpAddr>().unwrap());
        assert!(!o.https);
        // Trusted peer, IPv6 client in X-Forwarded-For.
        let o = resolve("127.0.0.1".parse().unwrap(), hdr(&[("x-forwarded-for", "2001:db8::7")]), &t());
        assert_eq!(o.client_ip, "2001:db8::7".parse::<IpAddr>().unwrap());
    }
    #[test]
    fn ipv6_loopback_peer_can_be_trusted_and_ipv6_any_does_not_cover_ipv4() {
        // `::1` trusted: its forwarded client is honoured.
        let trusted = vec![Cidr::parse("::1").unwrap()];
        let o = resolve("::1".parse().unwrap(), hdr(&[("x-forwarded-for", "9.9.9.9"), ("x-forwarded-proto", "https")]), &trusted);
        assert_eq!(o.client_ip, "9.9.9.9".parse::<IpAddr>().unwrap());
        assert!(o.https);
        // `::/0` is the whole IPv6 space only; a plain (or mapped) IPv4 peer is not covered.
        let any6 = Cidr::parse("::/0").unwrap();
        assert!(any6.contains("2001:db8::1".parse().unwrap()));
        assert!(!any6.contains("10.0.0.1".parse().unwrap()));
        assert!(!any6.contains("::ffff:10.0.0.1".parse().unwrap()));
    }
    #[test]
    fn cidr_length_with_leading_zero_or_out_of_range_digits() {
        // A leading zero is still plain digits: /08 equals /8.
        assert_eq!(Cidr::parse("10.0.0.0/08"), Cidr::parse("10.0.0.0/8"));
        // Too large for u8, or above the family maximum, is rejected.
        assert!(Cidr::parse("10.0.0.0/256").is_none());
        assert!(Cidr::parse("10.0.0.0/999").is_none());
        assert!(Cidr::parse("::1/129").is_none());
    }
    #[test]
    fn xff_all_hops_trusted_gives_leftmost_and_empty_list_is_ok() {
        let trusted = Cidr::parse_list("10.0.0.0/8, 192.168.0.0/16").unwrap();
        let get = |k: &str| match k {
            "x-forwarded-for" => Some("10.1.1.1, 192.168.1.1, 10.2.2.2".to_string()),
            _ => None,
        };
        let o = resolve("10.9.9.9".parse().unwrap(), get, &trusted);
        // Every hop is a trusted proxy, so the leftmost entry ends up as the client.
        assert_eq!(o.client_ip, "10.1.1.1".parse::<IpAddr>().unwrap());
        assert!(Cidr::parse_list("").unwrap().is_empty());
        assert!(Cidr::parse_list(" , ,").unwrap().is_empty());
    }
    #[test]
    fn xff_stops_at_first_untrusted_hop_even_when_trusted_ones_sit_further_left() {
        let trusted = Cidr::parse_list("10.0.0.0/8").unwrap();
        let get = |k: &str| match k {
            "x-forwarded-for" => Some("10.1.1.1, 8.8.8.8, 10.2.2.2".to_string()),
            _ => None,
        };
        let o = resolve("10.9.9.9".parse().unwrap(), get, &trusted);
        // Walking from the right: 10.2.2.2 is trusted, 8.8.8.8 is not, so it is the client.
        assert_eq!(o.client_ip, "8.8.8.8".parse::<IpAddr>().unwrap());
    }
    #[test]
    fn ipv4_cidr_never_matches_native_ipv6_and_empty_first_forwarded_host_falls_back() {
        // An IPv4 network does not cover a native IPv6 address, and a bare IPv6 address is an exact /128.
        let v4 = Cidr::parse("10.0.0.0/8").unwrap();
        assert!(!v4.contains("2001:db8::1".parse().unwrap()));
        let one = Cidr::parse("2001:db8::1").unwrap();
        assert!(one.contains("2001:db8::1".parse().unwrap()));
        assert!(!one.contains("2001:db8::2".parse().unwrap()));
        // The first X-Forwarded-Host value is empty, so the plain Host header is used instead.
        let trusted = Cidr::parse_list("10.0.0.0/8").unwrap();
        let get = |k: &str| match k {
            "x-forwarded-host" => Some(", evil.example".to_string()),
            "host" => Some("app.example".to_string()),
            _ => None,
        };
        let o = resolve("10.0.0.1".parse().unwrap(), get, &trusted);
        assert_eq!(o.host.as_deref(), Some("app.example"));
    }
    #[test]
    fn cidr_with_a_second_slash_or_empty_address_is_invalid() {
        // Only one slash is allowed, and the address part must not be empty.
        assert!(Cidr::parse("10.0.0.0/8/9").is_none());
        assert!(Cidr::parse("/8").is_none());
        assert!(Cidr::parse_list("10.0.0.0/8, 10.0.0.0/8/9").is_err());
    }
    #[test]
    fn trusted_peer_with_proto_but_no_xff_keeps_peer_as_client_and_is_https() {
        let peer: IpAddr = "10.0.0.7".parse().unwrap();
        let get = hdr(&[("x-forwarded-proto", "https"), ("host", "app.example")]);
        let o = resolve(peer, get, &t());
        assert_eq!(o.client_ip, peer);
        assert!(o.https);
        assert_eq!(o.host.as_deref(), Some("app.example"));
        assert_eq!(o.prefix, "");
    }
    #[test]
    fn xff_ipv6_zero_hop_and_upper_case_https_with_forwarded_host_case_kept() {
        let peer: IpAddr = "10.0.0.7".parse().unwrap();
        // An unspecified address is still a valid, untrusted client hop.
        let get = hdr(&[("x-forwarded-for", "::"), ("x-forwarded-proto", "HTTPS"), ("x-forwarded-host", "App.Example")]);
        let o = resolve(peer, get, &t());
        assert_eq!(o.client_ip, "::".parse::<IpAddr>().unwrap());
        assert!(o.https);
        // Host letter case is kept as sent.
        assert_eq!(o.host.as_deref(), Some("App.Example"));
    }

    #[test]
    fn untrusted_peer_without_host_has_none_and_inner_double_slash_prefix_is_kept() {
        let peer: IpAddr = "203.0.113.9".parse().unwrap();
        let o = resolve(peer, hdr(&[("x-forwarded-host", "evil.example")]), &t());
        assert_eq!(o.host, None);
        assert_eq!(o.client_ip, peer);
        let trusted: IpAddr = "10.0.0.7".parse().unwrap();
        let o = resolve(trusted, hdr(&[("x-forwarded-prefix", "/a//b")]), &t());
        assert_eq!(o.prefix, "/a//b");
        // an empty first X-Forwarded-Proto value is not https, even if a later one says https
        let o = resolve(trusted, hdr(&[("x-forwarded-proto", ", https")]), &t());
        assert!(!o.https);
    }

    #[test]
    fn cidr_slash_31_covers_exactly_two_addresses() {
        let c = Cidr::parse("10.0.0.4/31").unwrap();
        assert!(c.contains("10.0.0.4".parse().unwrap()));
        assert!(c.contains("10.0.0.5".parse().unwrap()));
        assert!(!c.contains("10.0.0.3".parse().unwrap()));
        assert!(!c.contains("10.0.0.6".parse().unwrap()));
    }

    #[test]
    fn ipv4_cidr_edges_and_untrusted_peer_cannot_claim_https() {
        let c = Cidr::parse("10.0.0.0/8").unwrap();
        assert!(c.contains("10.0.0.0".parse().unwrap()));
        assert!(c.contains("10.255.255.255".parse().unwrap()));
        assert!(!c.contains("9.255.255.255".parse().unwrap()));
        assert!(!c.contains("11.0.0.0".parse().unwrap()));
        let peer: IpAddr = "11.0.0.1".parse().unwrap();
        let o = resolve(peer, hdr(&[("x-forwarded-proto", "https")]), &t());
        assert!(!o.https);
    }

    #[test]
    fn cidr_slash_30_and_ipv6_slash_127_boundaries() {
        let c = Cidr::parse("10.0.0.8/30").unwrap();
        for ok in ["10.0.0.8", "10.0.0.11"] {
            assert!(c.contains(ok.parse().unwrap()), "{ok}");
        }
        for bad in ["10.0.0.7", "10.0.0.12"] {
            assert!(!c.contains(bad.parse().unwrap()), "{bad}");
        }
        let c6 = Cidr::parse("2001:db8::2/127").unwrap();
        assert!(c6.contains("2001:db8::2".parse().unwrap()));
        assert!(c6.contains("2001:db8::3".parse().unwrap()));
        assert!(!c6.contains("2001:db8::1".parse().unwrap()));
        assert!(!c6.contains("2001:db8::4".parse().unwrap()));
    }

    #[test]
    fn cidr_with_inner_space_around_slash_and_parse_list_trims_each_entry() {
        // Spaces around the slash are tolerated; a list entry is trimmed before parsing.
        assert_eq!(Cidr::parse("10.0.0.0 / 8"), Cidr::parse("10.0.0.0/8"));
        let list = Cidr::parse_list(" 10.0.0.0/8 ,\t127.0.0.1 ").unwrap();
        assert_eq!(list.len(), 2);
        assert!(list[0].contains("10.9.9.9".parse().unwrap()));
        assert!(list[1].contains("127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn prefix_keeps_colon_percent_and_tilde_but_drops_inner_tab() {
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        for (raw, want) in [("/a:b/", "/a:b"), ("/a%20b", "/a%20b"), ("/~user/", "/~user"), ("/a\tb", "")] {
            let o = resolve(peer, hdr(&[("x-forwarded-prefix", raw)]), &t());
            assert_eq!(o.prefix, want, "{raw:?}");
        }
    }

    #[test]
    fn parse_list_mixes_families_and_xff_picks_ipv6_client_behind_mixed_trust() {
        let list = Cidr::parse_list("10.0.0.0/8, ::1, fd00::/8").unwrap();
        assert_eq!(list.len(), 3);
        let peer: IpAddr = "10.1.1.1".parse().unwrap();
        let o = resolve(peer, hdr(&[("x-forwarded-for", "2001:db8::9, fd00::5, 10.2.2.2")]), &list);
        assert_eq!(o.client_ip, "2001:db8::9".parse::<IpAddr>().unwrap());
        assert!(!list[0].contains("fd00::1".parse().unwrap()));
        assert!(list[2].contains("fd00::1".parse().unwrap()));
    }

    #[test]
    fn mapped_peer_matches_ipv4_trust_list_and_untrusted_forged_prefix_is_ignored() {
        let list = Cidr::parse_list("192.168.0.0/16").unwrap();
        let peer: IpAddr = "::ffff:192.168.1.1".parse().unwrap();
        let o = resolve(peer, hdr(&[("x-forwarded-for", "5.6.7.8"), ("x-forwarded-prefix", "/p")]), &list);
        assert_eq!(o.client_ip, "5.6.7.8".parse::<IpAddr>().unwrap());
        assert_eq!(o.prefix, "/p");
        let out: IpAddr = "::ffff:192.169.0.1".parse().unwrap();
        let o2 = resolve(out, hdr(&[("x-forwarded-for", "5.6.7.8"), ("x-forwarded-prefix", "/p")]), &list);
        assert_eq!(o2.client_ip, out);
        assert_eq!(o2.prefix, "");
    }

    #[test]
    fn bare_mapped_address_is_an_exact_ipv4_host_and_slash_95_stays_ipv6() {
        // `::ffff:10.0.0.5` with no length means /128, which is the single IPv4 host 10.0.0.5.
        let c = Cidr::parse("::ffff:10.0.0.5").unwrap();
        assert!(c.contains("10.0.0.5".parse().unwrap()));
        assert!(c.contains("::ffff:10.0.0.5".parse().unwrap()));
        assert!(!c.contains("10.0.0.6".parse().unwrap()));
        // One bit shorter than the mapped prefix (/95) is a plain IPv6 range, so no IPv4 peer matches.
        let c95 = Cidr::parse("::ffff:0.0.0.0/95").unwrap();
        assert!(!c95.contains("10.0.0.5".parse().unwrap()));
    }

    #[test]
    fn garbage_xff_keeps_peer_but_proto_host_and_prefix_are_still_honoured() {
        let list = Cidr::parse_list("10.0.0.0/8").unwrap();
        let peer: IpAddr = "10.0.0.2".parse().unwrap();
        let o = resolve(
            peer,
            hdr(&[
                ("x-forwarded-for", "not-an-ip"),
                ("x-forwarded-proto", "https"),
                ("x-forwarded-host", "site.example"),
                ("x-forwarded-prefix", "/app"),
            ]),
            &list,
        );
        assert_eq!(o.client_ip, peer);
        assert!(o.https);
        assert_eq!(o.host.as_deref(), Some("site.example"));
        assert_eq!(o.prefix, "/app");
    }

    #[test]
    fn prefix_keeps_single_dot_segments_but_drops_triple_dots_and_del() {
        let list = Cidr::parse_list("127.0.0.1").unwrap();
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        let p = |v: &'static str| resolve(peer, hdr(&[("x-forwarded-prefix", v)]), &list).prefix;
        // A single dot is harmless and kept; any ".." (including "...") is rejected.
        assert_eq!(p("/a/./b"), "/a/./b");
        assert_eq!(p("/a/.../b"), "");
        // DEL (0x7f) is a control character and is rejected.
        assert_eq!(p("/a\u{7f}b"), "");
    }

    #[test]
    fn cidr_slash_1_splits_the_ipv4_space_in_half() {
        let c = Cidr::parse("128.0.0.0/1").unwrap();
        assert!(c.contains("128.0.0.0".parse().unwrap()));
        assert!(c.contains("255.255.255.255".parse().unwrap()));
        assert!(!c.contains("127.255.255.255".parse().unwrap()));
        assert!(!c.contains("0.0.0.0".parse().unwrap()));
    }

    #[test]
    fn strip_prefix_needs_a_leading_slash_and_a_lone_dot_prefix_is_kept() {
        // A path without a leading slash never starts with the prefix, so it is returned unchanged.
        assert_eq!(strip_prefix("app/x", "/app"), "app/x");
        assert_eq!(strip_prefix("/app/x", "/app"), "/x");
        // A prefix that is only a dot is harmless and kept as "/." (".." is what gets rejected).
        let list = Cidr::parse_list("127.0.0.1").unwrap();
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        let o = resolve(peer, hdr(&[("x-forwarded-prefix", "/./")]), &list);
        assert_eq!(o.prefix, "/.");
        assert_eq!(strip_prefix("/./x", &o.prefix), "/x");
    }

    #[test]
    fn mapped_slash_120_acts_like_ipv4_slash_24() {
        let c = Cidr::parse("::ffff:10.0.0.0/120").unwrap();
        assert!(c.contains("10.0.0.0".parse().unwrap()));
        assert!(c.contains("10.0.0.255".parse().unwrap()));
        assert!(!c.contains("10.0.1.0".parse().unwrap()));
        assert!(!c.contains("9.255.255.255".parse().unwrap()));
    }

    #[test]
    fn uppercase_mapped_hop_is_trusted_and_all_mapped_chain_gives_leftmost() {
        let list = Cidr::parse_list("127.0.0.1, 10.0.0.0/8").unwrap();
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        // An upper-case IPv4-mapped hop inside the trusted range is skipped like a plain IPv4 hop.
        let o = resolve(peer, hdr(&[("x-forwarded-for", "1.2.3.4, ::FFFF:10.0.0.5")]), &list);
        assert_eq!(o.client_ip, "1.2.3.4".parse::<IpAddr>().unwrap());
        // When every hop is a trusted (mapped) address, the leftmost one is the client.
        let o = resolve(peer, hdr(&[("x-forwarded-for", "::ffff:10.0.0.9, ::FFFF:10.0.0.5")]), &list);
        assert_eq!(o.client_ip, "::ffff:10.0.0.9".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn repeated_untrusted_client_entries_pick_the_rightmost_and_ignore_nothing_left() {
        let list = Cidr::parse_list("127.0.0.1").unwrap();
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        // The same untrusted address repeated: the rightmost untrusted hop is the client.
        let o = resolve(peer, hdr(&[("x-forwarded-for", "1.2.3.4, 1.2.3.4")]), &list);
        assert_eq!(o.client_ip, "1.2.3.4".parse::<IpAddr>().unwrap());
        // A forged left entry never wins over the rightmost untrusted one.
        let o = resolve(peer, hdr(&[("x-forwarded-for", "6.6.6.6, 1.2.3.4, 127.0.0.1")]), &list);
        assert_eq!(o.client_ip, "1.2.3.4".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn slash_32_and_slash_128_match_only_the_exact_host() {
        let c = Cidr::parse("0.0.0.0/32").unwrap();
        assert!(c.contains("0.0.0.0".parse().unwrap()));
        assert!(!c.contains("0.0.0.1".parse().unwrap()));
        let c = Cidr::parse("::/128").unwrap();
        assert!(c.contains("::".parse().unwrap()));
        assert!(!c.contains("::1".parse().unwrap()));
        // A /128 never matches an IPv4 address.
        assert!(!c.contains("0.0.0.0".parse().unwrap()));
    }

    #[test]
    fn parse_list_skips_blank_entries_but_rejects_after_them() {
        let l = Cidr::parse_list("10.0.0.0/8,, ,127.0.0.1").unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(Cidr::parse_list("10.0.0.0/8,,nope").unwrap_err(), "nope");
        // Tab-only entries count as blank too.
        assert_eq!(Cidr::parse_list("\t,::1").unwrap().len(), 1);
    }

    #[test]
    fn blank_proto_and_prefix_from_trusted_peer_mean_http_and_no_prefix() {
        let list = Cidr::parse_list("127.0.0.1").unwrap();
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        // Whitespace-only values are ignored: plain http, empty prefix, Host kept.
        let o = resolve(
            peer,
            hdr(&[("x-forwarded-proto", "   "), ("x-forwarded-prefix", "   "), ("host", "app.example")]),
            &list,
        );
        assert!(!o.https);
        assert_eq!(o.prefix, "");
        assert_eq!(o.host.as_deref(), Some("app.example"));
        assert_eq!(o.client_ip, peer);
    }

    #[test]
    fn forwarded_host_trailing_comma_and_ipv6_loopback_peer() {
        let list = Cidr::parse_list("::1").unwrap();
        let peer: IpAddr = "::1".parse().unwrap();
        // A trailing comma still yields the first host value.
        let o = resolve(
            peer,
            hdr(&[("x-forwarded-host", "app.example,"), ("x-forwarded-for", " 2001:DB8::7 ")]),
            &list,
        );
        assert_eq!(o.host.as_deref(), Some("app.example"));
        // Surrounding spaces and upper-case hex parse to the same IPv6 client.
        assert_eq!(o.client_ip, "2001:db8::7".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn ipv6_slash_48_covers_exactly_its_network() {
        let c = Cidr::parse("2001:db8:1::/48").unwrap();
        assert!(c.contains("2001:db8:1::".parse().unwrap()));
        assert!(c.contains("2001:db8:1:ffff:ffff:ffff:ffff:ffff".parse().unwrap()));
        assert!(!c.contains("2001:db8:2::".parse().unwrap()));
        assert!(!c.contains("2001:db8:0:ffff::1".parse().unwrap()));
        assert!(!c.contains("10.0.0.1".parse().unwrap()));
    }

    #[test]
    fn untrusted_middle_hop_is_the_client_even_with_trusted_hop_on_the_right() {
        let get = hdr(&[("x-forwarded-for", "1.1.1.1, 2.2.2.2, 10.0.0.9")]);
        let o = resolve("127.0.0.1".parse().unwrap(), get, &t());
        assert_eq!(o.client_ip, "2.2.2.2".parse::<IpAddr>().unwrap());
        assert!(!o.https);
        assert_eq!(o.prefix, "");
    }

    #[test]
    fn repeated_header_lines_are_joined_so_the_proxy_appended_line_decides() {
        let mut h = hyper::HeaderMap::new();
        h.append("x-forwarded-for", "6.6.6.6".parse().unwrap());
        h.append("x-forwarded-for", "198.51.100.7, 10.1.1.1".parse().unwrap());
        assert_eq!(
            joined_header(&h, "x-forwarded-for").as_deref(),
            Some("6.6.6.6, 198.51.100.7, 10.1.1.1")
        );
        assert_eq!(joined_header(&h, "x-forwarded-proto"), None);
        let o = resolve("127.0.0.1".parse().unwrap(), |k| joined_header(&h, k), &t());
        assert_eq!(o.client_ip, "198.51.100.7".parse::<IpAddr>().unwrap());
    }
}
