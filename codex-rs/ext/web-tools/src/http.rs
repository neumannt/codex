//! HTTP access for the web tools.
//!
//! The tools run in the harness process, outside the sandbox. `web_fetch` requests go
//! through a policy-enforcing proxy (see [`crate::egress`]), which refuses local and private
//! addresses after name resolution. As a first line of defense, and for clearer messages,
//! URLs are also checked here: only `http` and `https`, and no literal local addresses or
//! `localhost` names, also on every redirect.

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::path::Path;
use std::time::Duration;

use reqwest::redirect;
use url::Host;
use url::Url;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_REDIRECTS: usize = 10;
const USER_AGENT: &str = concat!(
    "Mozilla/5.0 (compatible; cortecs-codex/",
    env!("CARGO_PKG_VERSION"),
    "; web_fetch)"
);
/// Header the network proxy sets on responses it generates when it blocks a request.
const PROXY_ERROR_HEADER: &str = "x-proxy-error";
pub(crate) const PROXY_REFUSED: &str = "the network proxy refused the connection: the host is local or private, is not allowed by the network policy, or is unreachable";

/// Whether `ip` is a globally routable address (not loopback, private, link-local, …).
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_ipv4(ip),
        IpAddr::V6(ip) => is_public_ipv6(ip),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b)) // shared address space (CGNAT)
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 198 && (b == 18 || b == 19))) // benchmarking
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    let segments = ip.segments();
    // NAT64 (64:ff9b::/96) embeds an IPv4 address.
    if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        let [_, _, _, _, _, _, hi, lo] = segments;
        let v4 = Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8);
        return is_public_ipv4(v4);
    }
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || (segments[0] & 0xfe00) == 0xfc00 // unique local
        || (segments[0] & 0xffc0) == 0xfe80 // link-local
        || (segments[0] & 0xffc0) == 0xfec0 // site-local (deprecated)
        || (segments[0] == 0x2001 && segments[1] == 0x0db8) // documentation
        || segments[..6] == [0, 0, 0, 0, 0, 0]) // IPv4-compatible
}

/// Checks scheme and, for literal IP hosts, the address. Host names are checked when
/// they are resolved.
pub(crate) fn check_url(url: &Url) -> Result<(), String> {
    match url.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(format!(
                "only http and https URLs are supported, not {scheme}:"
            ));
        }
    }
    let blocked = match url.host() {
        None => return Err("the URL has no host".to_string()),
        Some(Host::Ipv4(ip)) => !is_public_ip(IpAddr::V4(ip)),
        Some(Host::Ipv6(ip)) => !is_public_ip(IpAddr::V6(ip)),
        Some(Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            domain == "localhost" || domain.ends_with(".localhost")
        }
    };
    if blocked {
        return Err(format!(
            "{} is a local or private address; web_fetch only reaches the public internet. Use the shell (e.g. curl) for local servers.",
            url.host_str().unwrap_or_default()
        ));
    }
    Ok(())
}

/// Client for `web_fetch`: every request goes through `proxy_url`, redirects are checked.
/// `ca_bundle` is the certificate authority of a proxy that intercepts HTTPS.
pub(crate) fn fetch_client(
    proxy_url: &str,
    ca_bundle: Option<&Path>,
) -> Result<reqwest::Client, String> {
    let policy = redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        match check_url(attempt.url()) {
            Ok(()) => attempt.follow(),
            Err(reason) => attempt.error(reason),
        }
    });
    let proxy = reqwest::Proxy::all(proxy_url)
        .map_err(|err| format!("invalid web_fetch proxy {proxy_url}: {err}"))?;
    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(policy)
        // Only the policy proxy: no proxies from the environment, no NO_PROXY exceptions.
        .no_proxy()
        .proxy(proxy);
    if let Some(ca_bundle) = ca_bundle {
        let pem = std::fs::read(ca_bundle).map_err(|err| {
            format!(
                "could not read the network proxy's CA certificate {}: {err}",
                ca_bundle.display()
            )
        })?;
        let certificates = reqwest::Certificate::from_pem_bundle(&pem).map_err(|err| {
            format!(
                "invalid network proxy CA certificate {}: {err}",
                ca_bundle.display()
            )
        })?;
        for certificate in certificates {
            builder = builder.add_root_certificate(certificate);
        }
    }
    builder.build().map_err(|err| err.to_string())
}

/// Client for the search APIs (fixed public endpoints).
pub(crate) fn api_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|err| err.to_string())
}

pub(crate) struct FetchedBody {
    pub(crate) final_url: Url,
    pub(crate) status: reqwest::StatusCode,
    pub(crate) content_type: Option<String>,
    pub(crate) body: Vec<u8>,
    pub(crate) truncated: bool,
}

/// GETs `url`, reading at most `max_bytes` of the body.
pub(crate) async fn fetch(
    client: &reqwest::Client,
    url: &Url,
    max_bytes: usize,
) -> Result<FetchedBody, String> {
    check_url(url)?;
    fetch_unchecked(client, url, max_bytes).await
}

/// [`fetch`] without the URL check, so tests can exercise the proxy's own checks.
pub(crate) async fn fetch_unchecked(
    client: &reqwest::Client,
    url: &Url,
    max_bytes: usize,
) -> Result<FetchedBody, String> {
    let mut response = client
        .get(url.clone())
        .header(
            reqwest::header::ACCEPT,
            "text/html,application/xhtml+xml,text/markdown;q=0.9,text/plain;q=0.9,application/json;q=0.8,*/*;q=0.5",
        )
        .header(reqwest::header::ACCEPT_LANGUAGE, "en;q=1.0, *;q=0.5")
        .send()
        .await
        .map_err(describe_fetch_error)?;
    if response.headers().contains_key(PROXY_ERROR_HEADER) {
        let reason = response
            .text()
            .await
            .unwrap_or_default()
            .chars()
            .take(500)
            .collect::<String>();
        let reason = reason.trim();
        return Err(if reason.is_empty() {
            format!("the network proxy blocked {url}")
        } else {
            format!("the network proxy blocked {url}: {reason}")
        });
    }
    let final_url = response.url().clone();
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let mut body = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = response.chunk().await.map_err(describe_fetch_error)? {
        let room = max_bytes - body.len();
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            truncated = true;
            break;
        }
        body.extend_from_slice(&chunk);
    }
    Ok(FetchedBody {
        final_url,
        status,
        content_type,
        body,
        truncated,
    })
}

/// Like [`describe_error`], but explains a refused proxy tunnel (the proxy answers a
/// blocked HTTPS `CONNECT` with an error status, which reqwest reports without detail).
fn describe_fetch_error(err: reqwest::Error) -> String {
    let message = describe_error(err);
    if message.contains("tunnel error") {
        format!("{PROXY_REFUSED} ({message})")
    } else {
        message
    }
}

/// Flattens a reqwest error with its causes (which carry the interesting part, e.g. the
/// resolver's "private address" message).
pub(crate) fn describe_error(err: reqwest::Error) -> String {
    let mut message = if err.is_timeout() {
        "the request timed out".to_string()
    } else {
        err.to_string()
    };
    let mut source = std::error::Error::source(&err);
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !message.contains(&cause_text) {
            message.push_str(": ");
            message.push_str(&cause_text);
        }
        source = cause.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn classifies_addresses() {
        for public in [
            "1.1.1.1",
            "93.184.215.14",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(is_public_ip(public.parse().unwrap()), "{public}");
        }
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
            "::7f00:1",
        ] {
            assert!(!is_public_ip(private.parse().unwrap()), "{private}");
        }
    }

    #[test]
    fn checks_urls() {
        let check = |url: &str| check_url(&Url::parse(url).unwrap()).is_ok();
        assert!(check("https://example.com/path"));
        assert!(check("http://1.1.1.1/"));
        assert!(!check("file:///etc/passwd"));
        assert!(!check("ftp://example.com/"));
        assert!(!check("http://localhost:8080/"));
        assert!(!check("http://app.localhost/"));
        assert!(!check("http://127.0.0.1/"));
        assert!(!check("http://[::1]/"));
        assert!(!check("http://169.254.169.254/latest/meta-data"));
        assert_eq!(
            check_url(&Url::parse("http://10.0.0.1/").unwrap()).unwrap_err(),
            "10.0.0.1 is a local or private address; web_fetch only reaches the public internet. Use the shell (e.g. curl) for local servers."
        );
    }
}
