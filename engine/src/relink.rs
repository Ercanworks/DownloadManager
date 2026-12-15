//! A new address for a plain file whose link expired, found on the page it came from (idea
//! from Mister Download Manager's "same file" lookup; our own code).
//!
//! Signed links (a CDN token, a key in the query) stop working after a while, and the page that
//! gave the link usually lists it again with a new key. The page (the download's Referer) is
//! asked again and its links are read: a link to the same host and path with another query is
//! the best candidate, a link whose last part is the file's name the next. A candidate is used
//! only once its answer is the same file: a file (not a web page) of the same size, so a link to
//! another file is never written into this one. Nothing found: the user's "Refresh download
//! address" (the browser) is still there.

use std::time::Duration;

use futures_util::StreamExt;
use regex::Regex;
use reqwest::header::{CONTENT_RANGE, COOKIE, RANGE, USER_AGENT};
use reqwest::{Client, StatusCode, Url};

use crate::download::is_web_page;

/// The page and each candidate's check get this long.
const TIMEOUT: Duration = Duration::from_secs(20);
/// At most this much of the page is read.
const PAGE_MAX: usize = 4 << 20;
/// At most this many candidates are checked.
const CHECKS: usize = 4;

/// What is known of the download whose link expired.
pub(crate) struct Lost<'a> {
    pub url: &'a str,
    pub headers: &'a [(String, String)],
    pub file_name: &'a str,
    /// The file's size, when data of it is already on disk (a candidate must have it).
    pub total: Option<u64>,
}

/// The page to look on: the Referer, if it is a web address other than the file's own.
pub(crate) fn page_of(url: &str, headers: &[(String, String)]) -> Option<String> {
    let referer = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("referer")).map(|(_, v)| v.trim())?;
    let page = Url::parse(referer).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
    (page.as_str() != url).then(|| page.to_string())
}

/// Finds the file's new address on `page`, checked to be the same file.
pub(crate) async fn find(client: &Client, page: &str, lost: &Lost<'_>) -> Option<String> {
    let html = fetch_page(client, page, lost).await?;
    let page_url = Url::parse(page).ok()?;
    for candidate in candidates(&html, &page_url, lost.url, lost.file_name).into_iter().take(CHECKS) {
        if same_file(client, &candidate, lost).await {
            return Some(candidate);
        }
    }
    None
}

/// The download's headers for its new address: its cookies and authorization only if the new
/// address is on the same site as the old one.
pub(crate) fn headers_for(new: &str, old: &str, headers: &[(String, String)]) -> Vec<(String, String)> {
    let keep_private = same_site(new, old);
    headers
        .iter()
        .filter(|(k, _)| keep_private || !(k.eq_ignore_ascii_case("cookie") || k.eq_ignore_ascii_case("authorization")))
        .filter(|(k, _)| !k.eq_ignore_ascii_case("range"))
        .cloned()
        .collect()
}

/// The download's cookies go to the page only if it is on the same site as the file.
fn same_site(a: &str, b: &str) -> bool {
    let site = |u: &str| {
        let host = Url::parse(u).ok()?.host_str()?.to_ascii_lowercase();
        Some(psl::domain_str(&host).map(str::to_owned).unwrap_or(host))
    };
    site(a).is_some_and(|x| Some(x) == site(b))
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

async fn fetch_page(client: &Client, page: &str, lost: &Lost<'_>) -> Option<String> {
    let mut rb = client.get(page).timeout(TIMEOUT);
    if let Some(ua) = header(lost.headers, "user-agent") {
        rb = rb.header(USER_AGENT, ua);
    }
    if let Some(cookie) = header(lost.headers, "cookie").filter(|_| same_site(page, lost.url)) {
        rb = rb.header(COOKIE, cookie);
    }
    let resp = rb.send().await.ok()?;
    if !resp.status().is_success() || !is_web_page(&resp) {
        return None;
    }
    let mut body = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = tokio::time::timeout(TIMEOUT, stream.next()).await.ok()? {
        body.extend_from_slice(&chunk.ok()?);
        if body.len() >= PAGE_MAX {
            break;
        }
    }
    Some(String::from_utf8_lossy(&body).into_owned())
}

/// Links on the page that may be the file, best first: the same host and path with another
/// query, then links whose last part is the file's name.
pub(crate) fn candidates(html: &str, page: &Url, old: &str, file_name: &str) -> Vec<String> {
    static ABSOLUTE: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r#"https?://[^\s"'<>()\\]+"#).unwrap());
    static ATTRIBUTE: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r#"(?i)\b(?:href|src|data-[a-z-]+)\s*=\s*["']([^"'<>]+)["']"#).unwrap());
    let Ok(old) = Url::parse(old) else { return Vec::new() };
    // Addresses quoted in scripts' JSON (`https:\/\/…`) and in attributes (`&amp;`).
    let text = html.replace("\\/", "/").replace("&amp;", "&");
    let found = ABSOLUTE
        .find_iter(&text)
        .map(|m| m.as_str().to_string())
        .chain(ATTRIBUTE.captures_iter(&text).map(|c| c[1].to_string()))
        .filter_map(|link| page.join(link.trim()).ok())
        .filter(|u| matches!(u.scheme(), "http" | "https"));

    let wanted = [last_part(&old), file_name.to_string()];
    let mut same_path = Vec::new();
    let mut same_name = Vec::new();
    for u in found {
        let link = u.to_string();
        if u == old || same_path.contains(&link) || same_name.contains(&link) {
            continue;
        }
        if same_address(u.as_str(), old.as_str()) {
            same_path.push(link);
        } else if wanted.iter().any(|w| !w.is_empty() && last_part(&u).eq_ignore_ascii_case(w)) {
            same_name.push(link);
        }
    }
    same_path.extend(same_name);
    same_path
}

/// The same host, port and path (the query may differ).
fn same_address(a: &str, b: &str) -> bool {
    let (Ok(a), Ok(b)) = (Url::parse(a), Url::parse(b)) else { return false };
    a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default() && a.path() == b.path()
}

/// The last part of an address's path, decoded ("a%20b.zip" → "a b.zip").
fn last_part(u: &Url) -> String {
    let last = u.path_segments().and_then(|mut s| s.next_back()).unwrap_or("");
    percent_encoding::percent_decode_str(last).decode_utf8_lossy().into_owned()
}

/// The candidate answers with a file (not a web page) of the download's size.
async fn same_file(client: &Client, candidate: &str, lost: &Lost<'_>) -> bool {
    let mut rb = client.get(candidate).timeout(TIMEOUT).header(RANGE, "bytes=0-0");
    for (k, v) in headers_for(candidate, lost.url, lost.headers) {
        rb = rb.header(k, v);
    }
    let Ok(resp) = rb.send().await else { return false };
    if !resp.status().is_success() || is_web_page(&resp) {
        return false;
    }
    // Nothing on disk to compare: only the same address under a new key is trusted.
    let Some(total) = lost.total else { return same_address(candidate, lost.url) };
    let size = if resp.status() == StatusCode::PARTIAL_CONTENT {
        // `bytes 0-0/<total>`: the answer to what was asked, and the whole file's size.
        resp.headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().strip_prefix("bytes 0-0/"))
            .and_then(|t| t.trim().parse::<u64>().ok())
    } else {
        resp.content_length()
    };
    size == Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_path_first_then_same_name_and_never_the_old_link() {
        let page = Url::parse("https://site.example/watch/12").unwrap();
        let old = "https://cdn.example/files/ep%2012.mp4?token=old&exp=1";
        let html = r#"
            <a href="https://cdn.example/files/ep%2012.mp4?token=old&amp;exp=1">old</a>
            <a href="/download/other.mp4">other</a>
            <a href="//mirror.example/x/ep%2012.mp4">mirror</a>
            <script>var src = "https:\/\/cdn.example\/files\/ep%2012.mp4?token=new&exp=2";</script>
        "#;
        assert_eq!(
            candidates(html, &page, old, "ep 12.mp4"),
            vec!["https://cdn.example/files/ep%2012.mp4?token=new&exp=2", "https://mirror.example/x/ep%2012.mp4"]
        );
    }

    #[test]
    fn page_is_the_referer_only_when_it_is_another_web_address() {
        let h = |v: &str| vec![("Referer".to_string(), v.to_string())];
        assert_eq!(page_of("https://a/f.zip", &h("https://site/p")), Some("https://site/p".into()));
        assert_eq!(page_of("https://a/f.zip", &h("https://a/f.zip")), None);
        assert_eq!(page_of("https://a/f.zip", &h("about:blank")), None);
        assert_eq!(page_of("https://a/f.zip", &[]), None);
    }
}
