//! Outbound HTTP for the importer, hardened against SSRF: every connection (including each
//! redirect hop) resolves through a resolver that refuses private, loopback, link-local,
//! CGNAT, multicast and unspecified addresses. Bodies are size-capped.
//!
//! `get` tries the app's own client, then the Mac's `/usr/bin/curl`: a different network stack
//! under its own name, which sites that turn away one client often let through. Neither pretends
//! to be anything else, and both go through the same private-address checks.

use anyhow::{Result, anyhow, bail};
use futures_util::StreamExt;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

pub fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT 100.64/10
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return public_ip(IpAddr::V4(v4));
            }
            let s = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local
                || (s[0] & 0xffc0) == 0xfe80) // link local
        }
    }
}

/// The host's public addresses; an error when it has none (unknown, or only on a private network).
pub async fn resolve_public(host: &str, port: u16) -> Result<Vec<SocketAddr>> {
    let h = host.trim_start_matches('[').trim_end_matches(']').to_string();
    let all: Vec<SocketAddr> = match tokio::task::spawn_blocking(move || (h.as_str(), port).to_socket_addrs()).await? {
        Ok(a) => a.collect(),
        Err(_) => vec![],
    };
    let public: Vec<SocketAddr> = all.iter().copied().filter(|a| public_ip(a.ip())).collect();
    if public.is_empty() {
        if all.is_empty() {
            bail!("{host} could not be found");
        }
        bail!("that address is on a private network and can't be imported from");
    }
    Ok(public)
}

struct SafeResolver;

impl Resolve for SafeResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = resolve_public(&host, 0).await.map_err(|e| Box::<dyn std::error::Error + Send + Sync>::from(e.to_string()))?;
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .dns_resolver(Arc::new(SafeResolver))
        .redirect(reqwest::redirect::Policy::custom(|a| {
            if a.previous().len() >= 5 {
                return a.error("too many redirects");
            }
            if !matches!(a.url().scheme(), "http" | "https") {
                return a.error("redirect to a non-web address");
            }
            // IP literals skip DNS, so check them here
            if let Some(url::Host::Ipv4(ip)) = a.url().host() {
                if !public_ip(IpAddr::V4(ip)) {
                    return a.error("redirect to a private address");
                }
            }
            if let Some(url::Host::Ipv6(ip)) = a.url().host() {
                if !public_ip(IpAddr::V6(ip)) {
                    return a.error("redirect to a private address");
                }
            }
            a.follow()
        }))
        .user_agent(UA)
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(8))
        .build()
        .expect("http client")
});

pub fn check_url(raw: &str) -> Result<url::Url> {
    let u = url::Url::parse(raw.trim()).map_err(|_| anyhow!("that doesn't look like a web address"))?;
    if !matches!(u.scheme(), "http" | "https") {
        bail!("only http and https addresses can be imported");
    }
    match u.host() {
        Some(url::Host::Ipv4(ip)) if !public_ip(IpAddr::V4(ip)) => bail!("that address is on a private network"),
        Some(url::Host::Ipv6(ip)) if !public_ip(IpAddr::V6(ip)) => bail!("that address is on a private network"),
        None => bail!("that address has no host"),
        _ => {}
    }
    if u.username() != "" || u.password().is_some() {
        bail!("addresses with passwords are not supported");
    }
    Ok(u)
}

#[derive(Debug)]
pub struct Fetched {
    pub url: url::Url,
    pub content_type: String,
    pub bytes: Vec<u8>,
    /// which client got it: "app" or "curl"
    pub client: &'static str,
}

/// Why a site gave no page, for callers that choose what to try next.
#[derive(Debug, Clone, PartialEq)]
pub enum Failure {
    /// The site answered with this status.
    Status(u16),
    /// No answer in time, or the connection dropped.
    Unreachable(String),
}

#[derive(Debug)]
pub struct FetchError {
    pub host: String,
    pub failure: Failure,
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.failure {
            Failure::Status(c @ (401 | 403 | 429 | 503)) => write!(f, "{} turned the download away ({c})", self.host),
            Failure::Status(c @ (404 | 410)) => write!(f, "{} has no page at that address ({c})", self.host),
            Failure::Status(c) => write!(f, "{} answered {c}", self.host),
            Failure::Unreachable(why) => write!(f, "could not reach {}: {why}", self.host),
        }
    }
}

impl std::error::Error for FetchError {}

pub fn failure(e: &anyhow::Error) -> Option<&Failure> {
    e.downcast_ref::<FetchError>().map(|f| &f.failure)
}

/// No such host: a mistyped address, or this computer is offline.
pub fn unknown_host(e: &anyhow::Error) -> bool {
    failure(e).is_none() && e.to_string().contains("could not be found")
}

/// The page is gone (404/410): another client won't find it either.
pub fn gone(e: &anyhow::Error) -> bool {
    matches!(failure(e), Some(Failure::Status(404 | 410)))
}

/// Routes turned off for testing the others, as `RECIPES_SKIP_FETCH=curl,browser`: here `direct` (the
/// app's own client) and `curl`, for every download; in the importer `http` (the page download as a
/// whole, leaving the archive's own downloads alone), `browser`, `archive` and `person`.
pub fn skipped(route: &str) -> bool {
    std::env::var("RECIPES_SKIP_FETCH").is_ok_and(|v| v.split(',').any(|r| r.trim() == route))
}

/// GET with a body cap: the app's own client, once more after a server error, then the Mac's curl.
/// Errors that another client can't change (too large, private address, page gone) come back at once.
pub async fn get(u: &url::Url, referer: Option<&str>, max: usize, accept: &str) -> Result<Fetched> {
    let first = if skipped("direct") { Err(FetchError { host: host(u), failure: Failure::Status(403) }.into()) } else { direct(u, referer, max, accept).await };
    let e = match first {
        Ok(f) => return Ok(f),
        Err(e) => e,
    };
    let e = match failure(&e) {
        None => return Err(e),
        Some(Failure::Status(404 | 410)) => return Err(e),
        Some(Failure::Status(500..=599)) if !skipped("direct") => {
            tokio::time::sleep(Duration::from_secs(1)).await;
            match direct(u, referer, max, accept).await {
                Ok(f) => return Ok(f),
                Err(e) => e,
            }
        }
        Some(_) => e,
    };
    if skipped("curl") || !Path::new(CURL).exists() {
        return Err(e);
    }
    match via_curl(u, referer, max, accept).await {
        Ok(f) => Ok(f),
        // curl's answer when it got one (a 404 behind the block is worth knowing), else the first
        Err(c) if failure(&c).is_some() => Err(c),
        Err(_) => Err(e),
    }
}

fn host(u: &url::Url) -> String {
    u.host_str().unwrap_or("the site").to_string()
}

/// The app's own client, with browser-like headers.
async fn direct(u: &url::Url, referer: Option<&str>, max: usize, accept: &str) -> Result<Fetched> {
    let mut req = CLIENT
        .get(u.clone())
        .header("Accept", accept)
        .header("Accept-Language", "en-US,en;q=0.9")
        .header("Sec-Fetch-Dest", if accept.starts_with("image") { "image" } else { "document" })
        .header("Sec-Fetch-Mode", if accept.starts_with("image") { "no-cors" } else { "navigate" })
        .header("Sec-Fetch-Site", if referer.is_some() { "cross-site" } else { "none" })
        .header("Upgrade-Insecure-Requests", "1");
    if let Some(r) = referer {
        req = req.header("Referer", r);
    }
    let res = match req.send().await {
        Ok(r) => r,
        // a refused private address is not a network failure: no other route may try it
        Err(e) if root_cause(&e).contains("private network") => bail!("that address is on a private network and can't be imported from"),
        Err(e) if root_cause(&e).contains("could not be found") => bail!("{} could not be found. Check the address, and that this computer is online.", host(u)),
        Err(e) => return Err(FetchError { host: host(u), failure: Failure::Unreachable(root_cause(&e)) }.into()),
    };
    let status = res.status();
    if !status.is_success() {
        return Err(FetchError { host: host(u), failure: Failure::Status(status.as_u16()) }.into());
    }
    let url = res.url().clone();
    let content_type = res.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    if res.content_length().is_some_and(|l| l as usize > max) {
        bail!("that file is too large");
    }
    let mut bytes = Vec::new();
    let mut stream = res.bytes_stream();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk?);
        if bytes.len() > max {
            bail!("that file is too large");
        }
    }
    Ok(Fetched { url, content_type, bytes, client: "app" })
}

const CURL: &str = "/usr/bin/curl";

/// The Mac's own curl, under its own name. The address is resolved and checked here, and curl is
/// pinned to that address with `--resolve`; redirects are followed here too, each one checked.
async fn via_curl(start: &url::Url, referer: Option<&str>, max: usize, accept: &str) -> Result<Fetched> {
    let mut u = start.clone();
    for _ in 0..=5 {
        let h = u.host_str().ok_or_else(|| anyhow!("that address has no host"))?.to_string();
        let port = u.port_or_known_default().unwrap_or(443);
        let ip = resolve_public(&h, port).await?[0].ip();
        let pin = match ip {
            IpAddr::V4(v4) => format!("{}:{port}:{v4}", h),
            IpAddr::V6(v6) => format!("{}:{port}:[{v6}]", h),
        };
        let mut cmd = tokio::process::Command::new(CURL);
        // -q first: ignore the user's ~/.curlrc
        cmd.args(["-q", "-sS", "--compressed", "--proto", "=http,https", "--max-time", "20", "--connect-timeout", "8"])
            .args(["--max-filesize", &max.to_string(), "--resolve", &pin])
            .args(["-H", &format!("Accept: {accept}"), "-H", "Accept-Language: en-US,en;q=0.9"])
            .args(["-w", "%{stderr}\nRECIPES\t%{http_code}\t%{redirect_url}\t%{content_type}\n"]);
        if let Some(r) = referer {
            cmd.args(["-e", r]);
        }
        cmd.arg("--url").arg(u.as_str()).kill_on_drop(true);
        let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
            .await
            .map_err(|_| FetchError { host: h.clone(), failure: Failure::Unreachable("no answer in time".into()) })??;
        let err = String::from_utf8_lossy(&out.stderr);
        let Some((code, redirect, content_type)) = curl_report(&err) else {
            let why = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("curl failed").trim().trim_start_matches("curl: ").to_string();
            if why.contains("Maximum file size") || out.status.code() == Some(63) {
                bail!("that file is too large");
            }
            return Err(FetchError { host: h, failure: Failure::Unreachable(why) }.into());
        };
        if code == 0 {
            let why = err.lines().find(|l| l.starts_with("curl:")).unwrap_or("no answer").trim_start_matches("curl: ").to_string();
            if out.status.code() == Some(63) {
                bail!("that file is too large");
            }
            return Err(FetchError { host: h, failure: Failure::Unreachable(why) }.into());
        }
        if (300..400).contains(&code) && !redirect.is_empty() {
            u = check_url(&redirect).map_err(|_| anyhow!("redirect to an address that can't be imported from"))?;
            continue;
        }
        if !(200..300).contains(&code) {
            return Err(FetchError { host: h, failure: Failure::Status(code) }.into());
        }
        if out.stdout.len() > max {
            bail!("that file is too large");
        }
        return Ok(Fetched { url: u, content_type, bytes: out.stdout, client: "curl" });
    }
    bail!("too many redirects")
}

/// The `-w` line curl writes last on stderr: (status, redirect address, content type).
fn curl_report(stderr: &str) -> Option<(u16, String, String)> {
    let line = stderr.lines().rev().find(|l| l.starts_with("RECIPES\t"))?;
    let mut f = line.splitn(4, '\t').skip(1);
    let code = f.next()?.trim().parse().ok()?;
    Some((code, f.next().unwrap_or("").trim().to_string(), f.next().unwrap_or("").trim().to_string()))
}

/// The Internet Archive's newest saved copy of a page: (its raw address, capture time `YYYYMMDDhhmmss`).
pub async fn archived(u: &url::Url) -> Result<(url::Url, String)> {
    let mut api = url::Url::parse("https://archive.org/wayback/available").unwrap();
    api.query_pairs_mut().append_pair("url", u.as_str());
    let f = get(&api, None, 256 * 1024, "application/json").await?;
    let v: serde_json::Value = serde_json::from_slice(&f.bytes).map_err(|_| anyhow!("the Internet Archive did not answer"))?;
    let c = &v["archived_snapshots"]["closest"];
    let ts = c["timestamp"].as_str().filter(|t| t.len() == 14 && t.bytes().all(|b| b.is_ascii_digit()));
    match (c["available"].as_bool(), c["status"].as_str(), ts) {
        (Some(true), Some("200"), Some(ts)) => Ok((wayback(u, ts), ts.to_string())),
        _ => bail!("the Internet Archive has no saved copy of this page"),
    }
}

/// `id_` asks for the page exactly as it was saved, without the archive's own links and toolbar.
pub fn wayback(u: &url::Url, ts: &str) -> url::Url {
    url::Url::parse(&format!("https://web.archive.org/web/{ts}id_/{u}")).unwrap()
}

/// "20260312101500" -> "12 March 2026".
pub fn capture_date(ts: &str) -> String {
    const M: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let n = |r: std::ops::Range<usize>| ts.get(r).and_then(|s| s.parse::<usize>().ok());
    match (n(0..4), n(4..6), n(6..8)) {
        (Some(y), Some(m @ 1..=12), Some(d)) => format!("{d} {} {y}", M[m - 1]),
        _ => ts.to_string(),
    }
}

fn root_cause(e: &(dyn std::error::Error + 'static)) -> String {
    let mut cur: &dyn std::error::Error = e;
    while let Some(s) = cur.source() {
        cur = s;
    }
    cur.to_string()
}

/// Image type from magic bytes (never trust the server's content-type).
pub fn image_type(b: &[u8]) -> Option<(&'static str, &'static str)> {
    if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(("image/jpeg", "jpg"))
    } else if b.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some(("image/png", "png"))
    } else if b.starts_with(b"GIF8") {
        Some(("image/gif", "gif"))
    } else if b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some(("image/webp", "webp"))
    } else if b.len() > 12 && &b[4..8] == b"ftyp" && (&b[8..12] == b"avif" || &b[8..12] == b"avis") {
        Some(("image/avif", "avif"))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_addresses_refused() {
        for ip in ["127.0.0.1", "10.1.2.3", "192.168.1.1", "172.20.0.1", "169.254.169.254", "100.64.0.1", "0.0.0.0", "::1", "fe80::1", "fd00::1", "::ffff:192.168.0.1"] {
            assert!(!public_ip(ip.parse().unwrap()), "{ip} treated as public");
        }
        for ip in ["93.184.216.34", "2606:4700::1111"] {
            assert!(public_ip(ip.parse().unwrap()));
        }
        assert!(check_url("http://192.168.1.1/x").is_err());
        assert!(check_url("file:///etc/passwd").is_err());
        assert!(check_url("http://[::1]/").is_err());
        assert!(check_url("https://example.com/recipe").is_ok());
    }

    #[tokio::test]
    async fn hostname_resolving_to_loopback_is_refused() {
        let u = check_url("http://localhost:9/").unwrap();
        assert!(get(&u, None, 1000, "*/*").await.is_err());
        let e = via_curl(&u, None, 1000, "*/*").await.unwrap_err();
        assert!(e.to_string().contains("private network"), "{e}");
    }

    #[test]
    fn failures_and_reports() {
        let blocked: anyhow::Error = FetchError { host: "x.com".into(), failure: Failure::Status(403) }.into();
        assert_eq!(failure(&blocked), Some(&Failure::Status(403)));
        assert!(!gone(&blocked));
        let missing: anyhow::Error = FetchError { host: "x.com".into(), failure: Failure::Status(410) }.into();
        assert!(gone(&missing));
        assert!(failure(&anyhow!("that file is too large")).is_none());
        let err = "curl: (6) whatever\nRECIPES\t301\thttps://x.com/b\ttext/html; charset=UTF-8\n";
        assert_eq!(curl_report(err), Some((301, "https://x.com/b".into(), "text/html; charset=UTF-8".into())));
        assert_eq!(curl_report("RECIPES\t200\t\t\n"), Some((200, String::new(), String::new())));
        assert_eq!(curl_report("curl: (7) Failed to connect"), None);
    }

    #[test]
    fn archive_addresses() {
        let u = url::Url::parse("https://example.com/pie/?x=1").unwrap();
        assert_eq!(wayback(&u, "20260312101500").as_str(), "https://web.archive.org/web/20260312101500id_/https://example.com/pie/?x=1");
        assert_eq!(capture_date("20260312101500"), "12 March 2026");
        assert_eq!(capture_date("garbage"), "garbage");
    }

    /// Needs the internet: `cargo test -p recipes-core fetch_live -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn fetch_live() {
        let u = check_url("https://example.com/").unwrap();
        let f = via_curl(&u, None, 1 << 20, "text/html").await.unwrap();
        assert!(String::from_utf8_lossy(&f.bytes).contains("Example Domain"));
    }
}
