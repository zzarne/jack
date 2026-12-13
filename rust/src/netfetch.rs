//! Shared HTTP-fetch hardening for provider / metadata / artwork requests.
//!
//! Every outbound fetch goes through one policy so provider URLs are treated
//! as **untrusted** (the assignment: SSRF-safe destinations, bounded sizes,
//! timeouts, bounded + validated redirects). Centralised here rather than
//! repeated per client.
//!
//! - [`client`]: a reqwest client with total + connect timeouts and a custom
//!   redirect policy that bounds the chain *and* rejects any redirect to an
//!   internal/loopback/link-local host.
//! - [`validate_url`]: SSRF-safe URL validation (scheme + destination) to run
//!   *before* a fetch.
//! - [`read_bounded`]: a body reader that enforces a size cap on the **actual
//!   streamed bytes** (a server may omit or lie about `Content-Length`).

use std::net::IpAddr;
use std::time::Duration;

/// Total request timeout — bounds a slow / malicious provider hanging a fill.
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// Connect timeout.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum redirects to follow (each target's host is validated).
pub const MAX_REDIRECTS: usize = 3;
/// Default maximum downloaded body size in bytes (25 MiB) — generous for
/// cover art, and an upper bound enforced on the streamed bytes.
pub const MAX_DOWNLOAD: usize = 25 * 1024 * 1024;
/// Maximum size for a *text* (JSON) metadata response (10 MiB).
pub const MAX_TEXT: usize = 10 * 1024 * 1024;

/// Build a hardened reqwest client: total + connect timeouts, a custom
/// redirect policy that bounds the chain **and** rejects any redirect to an
/// internal/loopback/link-local host, and the given user agent.
pub fn client(user_agent: &str) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(user_agent)
        .timeout(TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            // own the host first so `attempt` is free to be consumed by the
            // follow/error actions below
            let host = attempt.url().host_str().map(str::to_string);
            if attempt.previous().len() >= MAX_REDIRECTS {
                attempt.error(format!("too many redirects (>{MAX_REDIRECTS})"))
            } else {
                match &host {
                    Some(h) if !is_internal_host(h) => attempt.follow(),
                    Some(h) => attempt.error(format!("redirect to an internal host '{h}'")),
                    None => attempt.error("redirect to a hostless URL"),
                }
            }
        }))
        .build()
}

/// Validate a provider URL is SSRF-safe **before** fetching: an `http`/`https`
/// scheme and a host that is not an internal/loopback/link-local/reserved
/// address. Returns the parsed URL or a rejection reason describing the
/// problem (so the cause is surfaced, never swallowed).
pub fn validate_url(url: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(url).map_err(|e| format!("invalid URL '{url}': {e}"))?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!("unsupported scheme '{other}' (need http/https)"));
        }
    }
    let host = url
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?;
    if is_internal_host(host) {
        return Err(format!("host '{host}' is internal/loopback/link-local"));
    }
    Ok(url)
}

/// Whether a host is an internal/loopback/link-local/reserved SSRF target: a
/// literal IP in a reserved range, or a common internal name. A hostname that
/// is not a literal is *not* rejected here (its resolution is the provider
/// DNS's domain); callers that must pin the resolved IP can resolve and check
/// each address with [`is_internal_ip`].
pub fn is_internal_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    // common internal names / reserved TLDs
    if h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
        || h == "metadata"
    {
        return true;
    }
    // strip IPv6 brackets, then try a literal-IP parse
    let bare = h.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return is_internal_ip(ip);
    }
    false
}

/// Whether an IP address is in a loopback / private / link-local / reserved
/// range (an SSRF target). Covers IPv4 and IPv6, including IPv4-mapped IPv6.
pub fn is_internal_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_documentation()
                // carrier-grade NAT 100.64/10 (not covered by is_private)
                || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local() // fc00::/7
                // link-local fe80::/10
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                // IPv4-mapped (::ffff:1.2.3.4) — check the embedded v4
                || v6
                    .to_ipv4_mapped()
                    .map(|v4| is_internal_ip(IpAddr::V4(v4)))
                    .unwrap_or(false)
        }
    }
}

/// The testable core of [`read_bounded`]: accumulate chunks into a buffer,
/// enforcing `max` on the total (pure — no I/O, so it is unit-testable without
/// a network).
pub fn accumulate_bounded<I: IntoIterator<Item = Vec<u8>>>(
    chunks: I,
    max: usize,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    for chunk in chunks {
        buf.extend_from_slice(&chunk);
        if buf.len() > max {
            return Err(format!("response body exceeds {max} bytes"));
        }
    }
    Ok(buf)
}

/// Read a response body as bytes, enforcing `max` on the **actual streamed
/// bytes** (not just `Content-Length`, which a server may omit or misreport).
/// Returns the body, or an error once the cap is exceeded.
pub async fn read_bounded(resp: reqwest::Response, max: usize) -> Result<Vec<u8>, String> {
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut total = 0usize;
    let mut resp = resp;
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        total += chunk.len();
        chunks.push(chunk.to_vec());
        if total > max {
            break; // over the cap: stop reading; accumulate_bounded errors
        }
    }
    accumulate_bounded(chunks, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_hosts_rejected() {
        // literal internal IPs (IPv4)
        for h in [
            "127.0.0.1",
            "10.0.0.5",
            "192.168.1.1",
            "172.16.0.1",
            "169.254.1.1",
            "0.0.0.0",
        ] {
            assert!(is_internal_host(h), "{h} should be internal");
        }
        // literal internal IPs (IPv6), including bracketed + mapped forms
        for h in ["::1", "[::1]", "fd00::1", "[fe80::1]", "::ffff:10.0.0.1"] {
            assert!(is_internal_host(h), "{h} should be internal");
        }
        // internal names
        for h in [
            "localhost",
            "LOCALHOST",
            "foo.local",
            "x.internal",
            "metadata",
        ] {
            assert!(is_internal_host(h), "{h} should be internal");
        }
    }

    #[test]
    fn external_hosts_allowed() {
        for h in [
            "example.com",
            "coverartarchive.org",
            "itunes.apple.com",
            "api.discogs.com",
            "musicbrainz.org",
            "93.184.216.34",        // a public IPv4
            "2001:4860:4860::8888", // a public IPv6 (Google DNS)
        ] {
            assert!(!is_internal_host(h), "{h} should be allowed");
        }
    }

    #[test]
    fn validate_url_scheme_and_destination() {
        // allowed: public http/https
        assert!(validate_url("https://coverartarchive.org/release/x").is_ok());
        assert!(validate_url("http://example.com/art.jpg").is_ok());
        // rejected: non-http(s) schemes (SSRF via file/gopher/...)
        assert!(validate_url("file:///etc/passwd").is_err());
        assert!(validate_url("gopher://example.com/").is_err());
        // rejected: internal literal destinations
        assert!(validate_url("http://127.0.0.1:8080/x").is_err());
        assert!(validate_url("http://169.254.169.254/latest").is_err());
        assert!(validate_url("http://[::1]/x").is_err());
        // rejected: localhost
        assert!(validate_url("http://localhost/art").is_err());
        // rejected: malformed
        assert!(validate_url("not a url").is_err());
    }

    #[test]
    fn accumulate_bounded_enforces_cap() {
        // under the cap → ok
        assert!(accumulate_bounded(vec![vec![b'x'; 100], vec![b'y'; 100]], 512).is_ok());
        // exactly the cap → ok
        assert!(accumulate_bounded(vec![vec![b'x'; 256], vec![b'y'; 256]], 512).is_ok());
        // over the cap → error (even though each chunk is small)
        assert!(accumulate_bounded(vec![vec![b'x'; 300], vec![b'y'; 300]], 512).is_err());
        // a single oversized chunk → error
        assert!(accumulate_bounded(vec![vec![b'x'; 600]], 512).is_err());
    }
}
