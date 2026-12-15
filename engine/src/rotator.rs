//! IP rotation: a local proxy that spreads one download's connections over a pool of
//! upstream HTTP proxies. Video servers that limit requests or bandwidth per IP then see
//! several IPs. Every new connection leaves through the next proxy of the pool; a proxy
//! that fails is skipped for a while. Hosts whose Cloudflare clearance cookie the browser
//! got are reached directly: that cookie is bound to the user's own IP.
//!
//! Pool lines: `host:port:user:pass` (Webshare's list format), `host:port`, or
//! `http://user:pass@host:port`.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::download::lock;

/// How long a proxy that failed is skipped.
const BAD_FOR: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq)]
struct Upstream {
    host: String,
    port: u16,
    /// Value of Proxy-Authorization ("" = none).
    auth: String,
}

#[derive(Default)]
struct Rotator {
    pool: Mutex<Vec<(Upstream, Option<Instant>)>>,
    next: AtomicUsize,
    direct: Mutex<HashSet<String>>,
    port: Mutex<Option<u16>>,
    /// Problem with the last list that was loaded (shown in Options).
    error: Mutex<Option<String>>,
}

static ROTATOR: LazyLock<Rotator> = LazyLock::new(Rotator::default);

fn parse_line(line: &str) -> Option<Upstream> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (user, pass, host, port) = if let Some(rest) = line.strip_prefix("http://").or_else(|| line.strip_prefix("https://")) {
        let rest = rest.trim_end_matches('/');
        let (cred, addr) = rest.rsplit_once('@').map_or((None, rest), |(c, a)| (Some(c), a));
        let (host, port) = addr.rsplit_once(':')?;
        let (user, pass) = cred.and_then(|c| c.split_once(':')).map_or((None, None), |(u, p)| (Some(u), Some(p)));
        (user, pass, host, port)
    } else {
        let parts: Vec<&str> = line.split(':').collect();
        match parts.as_slice() {
            [host, port] => (None, None, *host, *port),
            [host, port, user, pass] => (Some(*user), Some(*pass), *host, *port),
            _ => return None,
        }
    };
    let port = port.parse().ok()?;
    if host.is_empty() || host.contains(char::is_whitespace) {
        return None;
    }
    let auth = match (user, pass) {
        (Some(u), Some(p)) => format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"))),
        _ => String::new(),
    };
    Some(Upstream { host: host.to_string(), port, auth })
}

/// Replaces the pool with the proxies listed in `text`; returns how many there are.
pub fn set_pool(text: &str) -> usize {
    let mut list: Vec<Upstream> = text.lines().filter_map(parse_line).collect();
    list.dedup();
    let n = list.len();
    *lock(&ROTATOR.pool) = list.into_iter().map(|u| (u, None)).collect();
    n
}

/// Loads the pool from a pasted list plus a source (a URL that returns the list, such as
/// Webshare's download link, or a text file). Returns the number of proxies.
pub async fn load(list: &str, source: &str, client: &reqwest::Client) -> usize {
    let mut text = list.to_string();
    let source = source.trim();
    let mut error = None;
    if source.starts_with("http://") || source.starts_with("https://") {
        match client.get(source).timeout(Duration::from_secs(20)).send().await.and_then(|r| r.error_for_status()) {
            Ok(r) => match r.text().await {
                Ok(t) => text.push_str(&format!("\n{t}")),
                Err(e) => error = Some(format!("The proxy list could not be read: {e}")),
            },
            Err(e) => error = Some(format!("The proxy list could not be downloaded: {e}")),
        }
    } else if !source.is_empty() {
        match std::fs::read_to_string(source) {
            Ok(t) => text.push_str(&format!("\n{t}")),
            Err(e) => error = Some(format!("The proxy list file could not be read: {e}")),
        }
    }
    let n = set_pool(&text);
    if n == 0 && error.is_none() && !text.trim().is_empty() {
        error = Some("No proxy was recognised in the list (host:port, host:port:user:pass or http://user:pass@host:port).".into());
    }
    *lock(&ROTATOR.error) = error;
    n
}

/// Proxies in the pool, and the problem with the last list (if any).
pub fn status() -> (usize, Option<String>) {
    (lock(&ROTATOR.pool).len(), lock(&ROTATOR.error).clone())
}

/// Hosts (and their subdomains) reached without a proxy.
pub fn add_direct(hosts: impl IntoIterator<Item = String>) {
    lock(&ROTATOR.direct).extend(hosts.into_iter().map(|h| h.trim_start_matches('.').to_ascii_lowercase()));
}

/// Address of the local rotating proxy (started on first use); None while the pool is empty.
pub async fn url() -> Option<String> {
    if lock(&ROTATOR.pool).is_empty() {
        return None;
    }
    if let Some(port) = *lock(&ROTATOR.port) {
        return Some(format!("http://127.0.0.1:{port}"));
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.ok()?;
    let port = listener.local_addr().ok()?.port();
    {
        let mut p = lock(&ROTATOR.port);
        if let Some(existing) = *p {
            return Some(format!("http://127.0.0.1:{existing}"));
        }
        *p = Some(port);
    }
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = handle(client).await;
            });
        }
    });
    Some(format!("http://127.0.0.1:{port}"))
}

fn is_direct(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    lock(&ROTATOR.direct).iter().any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// The next proxy that has not failed recently.
fn next_upstream() -> Option<Upstream> {
    let pool = lock(&ROTATOR.pool);
    let now = Instant::now();
    for _ in 0..pool.len() {
        let i = ROTATOR.next.fetch_add(1, Ordering::Relaxed) % pool.len();
        if pool[i].1.is_none_or(|until| until <= now) {
            return Some(pool[i].0.clone());
        }
    }
    None
}

fn mark_bad(u: &Upstream) {
    if let Some(entry) = lock(&ROTATOR.pool).iter_mut().find(|(x, _)| x == u) {
        entry.1 = Some(Instant::now() + BAD_FOR);
    }
}

/// Reads up to the end of the header block; returns (head, bytes read after it).
async fn read_head(sock: &mut TcpStream) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(i) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = data.split_off(i + 4);
            return Ok((data, rest));
        }
        if data.len() > 65536 {
            return Err(std::io::Error::other("header too long"));
        }
        let n = sock.read(&mut buf).await?;
        if n == 0 {
            return Err(std::io::Error::other("connection closed"));
        }
        data.extend_from_slice(&buf[..n]);
    }
}

async fn connect(host: &str, port: u16) -> std::io::Result<TcpStream> {
    tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| std::io::Error::other("connect timed out"))?
}

/// A connection through the next working proxy (up to three are tried). For a tunnel the
/// proxy is asked to CONNECT; plain HTTP requests are passed on with the proxy's login.
async fn via_upstream(host: &str, port: u16, head: &[u8], tunnel: bool) -> std::io::Result<(TcpStream, Vec<u8>)> {
    for _ in 0..3 {
        let Some(up) = next_upstream() else { break };
        let auth = if up.auth.is_empty() { String::new() } else { format!("Proxy-Authorization: {}\r\n", up.auth) };
        let attempt = async {
            let mut sock = connect(&up.host, up.port).await?;
            if tunnel {
                sock.write_all(format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n{auth}\r\n").as_bytes()).await?;
                let (reply, _) = tokio::time::timeout(CONNECT_TIMEOUT, read_head(&mut sock))
                    .await
                    .map_err(|_| std::io::Error::other("proxy did not answer"))??;
                let status = String::from_utf8_lossy(&reply[..reply.len().min(20)]).to_string();
                if !(status.starts_with("HTTP/1.1 200") || status.starts_with("HTTP/1.0 200")) {
                    return Err(std::io::Error::other(format!("proxy refused: {status}")));
                }
                Ok((sock, Vec::new()))
            } else {
                // The head always ends with an empty line, so the request line has its CRLF.
                let split = head.windows(2).position(|w| w == b"\r\n").unwrap_or(0);
                let mut first = head[..split + 2].to_vec();
                first.extend_from_slice(auth.as_bytes());
                first.extend_from_slice(&head[split + 2..]);
                Ok((sock, first))
            }
        };
        match attempt.await {
            Ok(r) => return Ok(r),
            Err(_) => mark_bad(&up),
        }
    }
    Err(std::io::Error::other("no working proxy in the pool"))
}

async fn handle(mut client: TcpStream) -> std::io::Result<()> {
    let (head, rest) = tokio::time::timeout(Duration::from_secs(30), read_head(&mut client))
        .await
        .map_err(|_| std::io::Error::other("no request"))??;
    let line = String::from_utf8_lossy(&head[..head.windows(2).position(|w| w == b"\r\n").unwrap_or(head.len())]).to_string();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let (host, port, tunnel) = if method.eq_ignore_ascii_case("CONNECT") {
        let (h, p) = target.rsplit_once(':').ok_or_else(|| std::io::Error::other("bad CONNECT"))?;
        (h.trim_matches(['[', ']']).to_string(), p.parse().unwrap_or(443), true)
    } else {
        let u = reqwest::Url::parse(target).map_err(|_| std::io::Error::other("bad request"))?;
        (u.host_str().unwrap_or("").to_string(), u.port_or_known_default().unwrap_or(80), false)
    };
    let result = if is_direct(&host) {
        connect(&host, port).await.map(|s| {
            let first = if tunnel {
                Vec::new()
            } else {
                // Origin servers want "GET /path", not the absolute address.
                let u = reqwest::Url::parse(target).ok();
                let path = u.as_ref().map(|u| match u.query() {
                    Some(q) => format!("{}?{q}", u.path()),
                    None => u.path().to_string(),
                });
                let version = line.split_whitespace().nth(2).unwrap_or("HTTP/1.1");
                let split = head.windows(2).position(|w| w == b"\r\n").unwrap_or(head.len());
                let mut f = format!("{method} {} {version}", path.unwrap_or_else(|| "/".into())).into_bytes();
                f.extend_from_slice(&head[split..]);
                f
            };
            (s, first)
        })
    } else {
        via_upstream(&host, port, &head, tunnel).await
    };
    let (mut upstream, first) = match result {
        Ok(r) => r,
        Err(e) => {
            let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await;
            return Err(e);
        }
    };
    if tunnel {
        client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
    }
    if !first.is_empty() {
        upstream.write_all(&first).await?;
    }
    if !rest.is_empty() {
        upstream.write_all(&rest).await?;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_formats() {
        let u = parse_line("1.2.3.4:8080:alice:secret").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("1.2.3.4", 8080));
        assert!(u.auth.starts_with("Basic "));
        assert_eq!(parse_line("proxy.example:3128").unwrap().auth, "");
        let u = parse_line("http://bob:pw@p.example:80/").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("p.example", 80));
        assert!(!u.auth.is_empty());
        assert!(parse_line("# comment").is_none());
        assert!(parse_line("nonsense").is_none());
    }
}
