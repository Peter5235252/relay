//! Web search (DuckDuckGo, keyless) and page fetching helpers.

use regex::Regex;
use std::net::IpAddr;
use std::sync::LazyLock;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// Search DuckDuckGo HTML endpoint and return up to `max` results.
pub async fn web_search(query: &str, max: usize) -> String {
    let max = max.clamp(1, 10);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36")
        .build()
        .unwrap_or_default();
    let url = format!(
        "https://html.duckduckgo.com/html/?q={}",
        urlencoding::encode(query)
    );
    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) => return format!("error: search request failed: {e}"),
    };
    if !resp.status().is_success() {
        return format!("error: search returned {}", resp.status());
    }
    let body = resp.text().await.unwrap_or_default();
    let results = parse_ddg(&body, max);
    if results.is_empty() {
        return "No results found.".to_owned();
    }
    let mut out = String::new();
    for (i, r) in results.iter().enumerate() {
        out.push_str(&format!(
            "{}. {}\n   {}\n   {}\n\n",
            i + 1,
            r.title,
            r.url,
            r.snippet
        ));
    }
    out
}

fn parse_ddg(html: &str, max: usize) -> Vec<SearchResult> {
    // Minimal parser: find result__a links and result__snippet text.
    let mut results = Vec::new();
    let re_link =
        regex::Regex::new(r#"<a[^>]*class="result__a"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#).ok();
    let re_snip = regex::Regex::new(r#"<a[^>]*class="result__snippet"[^>]*>(.*?)</a>"#).ok();
    let snippets: Vec<String> = re_snip
        .as_ref()
        .map(|r| {
            r.captures_iter(html)
                .map(|c| strip_tags(c.get(1).map(|m| m.as_str()).unwrap_or("")))
                .collect()
        })
        .unwrap_or_default();
    if let Some(re) = re_link {
        for (i, cap) in re.captures_iter(html).enumerate() {
            if i >= max {
                break;
            }
            let raw_url = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let url = decode_ddg_url(raw_url);
            let title = strip_tags(cap.get(2).map(|m| m.as_str()).unwrap_or(""));
            let snippet = snippets.get(i).cloned().unwrap_or_default();
            if !title.is_empty() {
                results.push(SearchResult {
                    title,
                    url,
                    snippet,
                });
            }
        }
    }
    results
}

fn decode_ddg_url(raw: &str) -> String {
    // DuckDuckGo wraps URLs in /l/?uddg=...
    if let Some(idx) = raw.find("uddg=") {
        let rest = &raw[idx + 5..];
        let end = rest.find('&').unwrap_or(rest.len());
        let encoded = &rest[..end];
        urlencoding::decode(encoded)
            .map(|s| s.into_owned())
            .unwrap_or_else(|_| encoded.to_owned())
    } else {
        raw.to_owned()
    }
}

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

/// True for addresses that must never be fetched (local, private, reserved).
fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                || o[0] == 0
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00
                || (seg[0] & 0xffc0) == 0xfe80
                || (seg[0] == 0x2001 && seg[1] == 0x0db8)
        }
    }
}

/// Validate scheme/host and resolve DNS, rejecting any blocked address.
async fn check_url(url: &reqwest::Url) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("only http(s) URLs allowed".to_owned());
    }
    let host = url.host_str().ok_or("URL has no host")?;
    let host_l = host.trim_end_matches('.').to_lowercase();
    if host_l == "localhost" || host_l.ends_with(".localhost") {
        return Err("local/private URLs are blocked".to_owned());
    }
    let port = url.port_or_known_default().ok_or("URL has no port")?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<IpAddr> = if let Ok(ip) = bare.parse::<IpAddr>() {
        vec![ip]
    } else {
        tokio::net::lookup_host((bare, port))
            .await
            .map_err(|e| format!("could not resolve host: {e}"))?
            .map(|a| a.ip())
            .collect()
    };
    if addrs.is_empty() || addrs.iter().any(|ip| is_blocked_ip(*ip)) {
        return Err("local/private URLs are blocked".to_owned());
    }
    Ok(())
}

pub async fn fetch_url(url: &str) -> String {
    let mut current = match reqwest::Url::parse(url.trim()) {
        Ok(u) => u,
        Err(e) => return format!("error: invalid URL: {e}"),
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36")
        .build()
        .unwrap_or_default();
    let mut redirects = 0;
    let mut resp = loop {
        if let Err(e) = check_url(&current).await {
            return format!("error: {e}");
        }
        let resp = match client.get(current.clone()).send().await {
            Ok(r) => r,
            Err(e) => return format!("error: fetch failed: {e}"),
        };
        if resp.status().is_redirection() {
            redirects += 1;
            if redirects > MAX_REDIRECTS {
                return "error: too many redirects".to_owned();
            }
            let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return format!("error: redirect {} without Location", resp.status());
            };
            current = match current.join(loc) {
                Ok(u) => u,
                Err(e) => return format!("error: bad redirect URL: {e}"),
            };
            continue;
        }
        break resp;
    };
    if !resp.status().is_success() {
        return format!("error: fetch returned {}", resp.status());
    }
    let mut buf: Vec<u8> = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let room = MAX_BODY_BYTES - buf.len();
                buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
                if buf.len() >= MAX_BODY_BYTES {
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => return format!("error: reading body failed: {e}"),
        }
    }
    let body = String::from_utf8_lossy(&buf);
    let text = strip_tags(&body);
    let trimmed: String = text.chars().take(8000).collect();
    if trimmed.trim().is_empty() {
        "No readable text content.".to_owned()
    } else {
        trimmed
    }
}

#[allow(clippy::expect_used)]
static RE_SCRIPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<script.*?</script>").expect("valid regex"));
#[allow(clippy::expect_used)]
static RE_STYLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<style.*?</style>").expect("valid regex"));
#[allow(clippy::expect_used)]
static RE_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").expect("valid regex"));
#[allow(clippy::expect_used)]
static RE_WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("valid regex"));

fn strip_tags(html: &str) -> String {
    // Remove script/style blocks, then tags, then collapse whitespace.
    let s = RE_SCRIPT.replace_all(html, " ");
    let s = RE_STYLE.replace_all(&s, " ");
    let s = RE_TAG.replace_all(&s, " ");
    RE_WS.replace_all(&s, " ").trim().to_owned()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod ssrf_tests {
    use super::*;

    #[test]
    fn blocked_ips() {
        for s in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "192.0.2.1",
            "100.64.0.1",
            "100.127.255.255",
            "::1",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "2001:db8::1",
        ] {
            assert!(is_blocked_ip(s.parse().unwrap()), "should block {s}");
        }
        for s in [
            "8.8.8.8",
            "1.1.1.1",
            "172.32.0.1",
            "100.128.0.1",
            "2606:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(!is_blocked_ip(s.parse().unwrap()), "should allow {s}");
        }
    }

    #[tokio::test]
    async fn rejects_local_urls() {
        for u in [
            "http://localhost/",
            "http://foo.localhost/",
            "http://[::1]/",
            "http://2130706433/",
            "http://0x7f.1/",
            "http://169.254.169.254/latest",
            "ftp://example.com/",
        ] {
            let out = fetch_url(u).await;
            assert!(out.starts_with("error:"), "{u} -> {out}");
        }
    }

    #[test]
    fn strips_tags() {
        assert_eq!(
            strip_tags("<style>a{}</style><p>Hi <b>x</b></p><script>1</script>"),
            "Hi x"
        );
    }
}
