//! End-to-end tests against a local HTTP server that can throttle, drop
//! connections, refuse extra connections and hide range support.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine::{AddRequest, DownloadInfo, Manager, State};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone)]
struct Opts {
    range: bool,
    length: bool,
    chunk: usize,
    delay: Duration,
    /// Chance (per mille) to drop the connection after each chunk.
    drop_per_mille: u64,
    max_conns: Option<usize>,
    /// Requests with these numbers (inclusive, 1-based) are accepted but never answered.
    silent: Option<(usize, usize)>,
    /// Cut off requests whose User-Agent claims to be a browser.
    reject_browser_ua: bool,
    /// The request with this number (1-based) waits this long after every chunk.
    slow: Option<(usize, Duration)>,
    /// Answer with Content-Type text/html (a login or "link expired" page).
    html: bool,
    /// Send this Last-Modified header.
    last_modified: Option<&'static str>,
    /// Requests after this many (1-based count) are answered 403 (an expired signed link).
    forbid_after: Option<usize>,
    /// Extra header lines (e.g. a checksum the server announces).
    extra: &'static str,
}

impl Default for Opts {
    fn default() -> Self {
        Opts { range: true, length: true, chunk: 16 * 1024, delay: Duration::ZERO, drop_per_mille: 0, max_conns: None, silent: None, reject_browser_ua: false, slow: None, html: false, last_modified: None, forbid_after: None, extra: "" }
    }
}

#[derive(Default)]
struct Stats {
    current: AtomicUsize,
    max_parallel: AtomicUsize,
    bytes_sent: AtomicU64,
    refused: AtomicUsize,
    requests: AtomicUsize,
}

fn data(len: usize) -> Arc<Vec<u8>> {
    let mut x: u64 = 0x2545F4914F6CDD1D;
    Arc::new(
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect(),
    )
}

async fn serve(data: Arc<Vec<u8>>, opts: Opts) -> (String, Arc<Stats>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/files/test%20file.bin", listener.local_addr().unwrap());
    let stats = Arc::new(Stats::default());
    let st = stats.clone();
    tokio::spawn(async move {
        let mut seed = 1u64;
        loop {
            let Ok((sock, _)) = listener.accept().await else { break };
            seed += 1;
            tokio::spawn(handle(sock, data.clone(), opts.clone(), st.clone(), seed));
        }
    });
    (url, stats)
}

async fn handle(mut sock: TcpStream, data: Arc<Vec<u8>>, opts: Opts, stats: Arc<Stats>, mut seed: u64) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match sock.read(&mut tmp).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    }
    let request = String::from_utf8_lossy(&buf).to_lowercase();
    let nth = stats.requests.fetch_add(1, Ordering::SeqCst) + 1;
    if opts.reject_browser_ua && (request.contains("user-agent: mozilla") || request.contains("referer:")) {
        return;
    }
    if opts.forbid_after.is_some_and(|n| nth > n) {
        let _ = sock.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        return;
    }
    if opts.silent.is_some_and(|(a, b)| (a..=b).contains(&nth)) {
        tokio::time::sleep(Duration::from_secs(3600)).await;
        return;
    }
    let current = stats.current.fetch_add(1, Ordering::SeqCst) + 1;
    struct Guard(Arc<Stats>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.current.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let _guard = Guard(stats.clone());
    if opts.max_conns.is_some_and(|m| current > m) {
        stats.refused.fetch_add(1, Ordering::SeqCst);
        let _ = sock.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        return;
    }
    stats.max_parallel.fetch_max(current, Ordering::SeqCst);

    let len = data.len() as u64;
    let range = request
        .lines()
        .find_map(|l| l.strip_prefix("range: bytes="))
        .and_then(|r| r.trim().split_once('-'))
        .map(|(a, b)| (a.parse::<u64>().unwrap(), b.parse::<u64>().map(|e| e + 1).unwrap_or(len).min(len)));
    let (start, end, head) = match range {
        Some((a, b)) if opts.range => (
            a,
            b,
            format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{}/{len}\r\nContent-Length: {}\r\nETag: \"v1\"\r\n",
                b - 1,
                b - a
            ),
        ),
        _ if opts.length => (0, len, format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n")),
        _ => (0, len, "HTTP/1.1 200 OK\r\n".to_string()),
    };
    let ctype = if opts.html { "text/html; charset=utf-8" } else { "application/octet-stream" };
    let modified = opts.last_modified.map(|d| format!("Last-Modified: {d}\r\n")).unwrap_or_default();
    let head = format!("{head}{modified}{}Content-Type: {ctype}\r\nConnection: close\r\n\r\n", opts.extra);
    if sock.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    let mut pos = start as usize;
    while pos < end as usize {
        let n = opts.chunk.min(end as usize - pos);
        if sock.write_all(&data[pos..pos + n]).await.is_err() {
            return;
        }
        stats.bytes_sent.fetch_add(n as u64, Ordering::Relaxed);
        pos += n;
        if !opts.delay.is_zero() {
            tokio::time::sleep(opts.delay).await;
        }
        if let Some((_, d)) = opts.slow.filter(|(n, _)| *n == nth) {
            tokio::time::sleep(d).await;
        }
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        if opts.drop_per_mille > 0 && (seed >> 33) % 1000 < opts.drop_per_mille {
            return;
        }
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("downloadmanager-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn manager(dir: &Path) -> Manager {
    let m = Manager::with_timeout(&dir.join("test.db"), Duration::from_secs(2), |_| {}).unwrap();
    let mut s = m.settings();
    s.download_dir = dir.join("out").to_string_lossy().into_owned();
    m.set_settings(s).unwrap();
    m
}

fn add(m: &Manager, url: &str) -> i64 {
    m.add(AddRequest { url: url.into(), start: true, ..Default::default() }).unwrap()
}

async fn wait_for(m: &Manager, id: i64, timeout: Duration, done: impl Fn(&DownloadInfo) -> bool) -> DownloadInfo {
    let deadline = Instant::now() + timeout;
    loop {
        let info = m.list().into_iter().find(|d| d.id == id).expect("download exists");
        if done(&info) {
            return info;
        }
        assert!(Instant::now() < deadline, "timed out, last state: {info:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn finished(m: &Manager, id: i64) -> DownloadInfo {
    wait_for(m, id, Duration::from_secs(90), |d| matches!(d.state, State::Completed | State::Error)).await
}

fn assert_file(info: &DownloadInfo, expected: &[u8]) {
    assert_eq!(info.state, State::Completed, "error: {:?}", info.error);
    let path = Path::new(&info.dir).join(&info.file_name);
    let got = std::fs::read(&path).unwrap();
    assert_eq!(got.len(), expected.len(), "size");
    assert!(got == expected, "content differs");
    assert!(!Path::new(&info.dir).join(format!("{}.mgpart", info.file_name)).exists(), "part file left behind");
}

#[tokio::test(flavor = "multi_thread")]
async fn uses_many_connections() {
    let dir = temp_dir("multi");
    let body = data(12 << 20);
    let (url, stats) = serve(body.clone(), Opts { delay: Duration::from_millis(4), ..Default::default() }).await;
    let m = manager(&dir);
    let id = add(&m, &url);
    let info = finished(&m, id).await;
    assert_file(&info, &body);
    assert_eq!(info.file_name, "test file.bin");
    assert!(info.resumable);
    assert!(stats.max_parallel.load(Ordering::SeqCst) >= 6, "parallel: {}", stats.max_parallel.load(Ordering::SeqCst));
    assert!(stats.bytes_sent.load(Ordering::SeqCst) < (body.len() as u64) * 11 / 10, "too much re-downloaded");
}

#[tokio::test(flavor = "multi_thread")]
async fn survives_dropped_connections() {
    let dir = temp_dir("flaky");
    let body = data(6 << 20);
    let (url, _) = serve(body.clone(), Opts { drop_per_mille: 15, ..Default::default() }).await;
    let m = manager(&dir);
    let id = add(&m, &url);
    assert_file(&finished(&m, id).await, &body);
}

#[tokio::test(flavor = "multi_thread")]
async fn works_without_range_support() {
    let dir = temp_dir("norange");
    let body = data(3 << 20);
    let (url, stats) = serve(body.clone(), Opts { range: false, ..Default::default() }).await;
    let m = manager(&dir);
    let id = add(&m, &url);
    let info = finished(&m, id).await;
    assert_file(&info, &body);
    assert!(!info.resumable);
    assert_eq!(stats.max_parallel.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn works_without_content_length() {
    let dir = temp_dir("nolength");
    let body = data((2 << 20) + 123);
    let (url, _) = serve(body.clone(), Opts { range: false, length: false, ..Default::default() }).await;
    let m = manager(&dir);
    let id = add(&m, &url);
    let info = finished(&m, id).await;
    assert_file(&info, &body);
    assert_eq!(info.total, Some(body.len() as u64));
}

#[tokio::test(flavor = "multi_thread")]
async fn adapts_to_connection_limit() {
    let dir = temp_dir("limit");
    let body = data(8 << 20);
    let (url, stats) =
        serve(body.clone(), Opts { max_conns: Some(2), delay: Duration::from_millis(1), ..Default::default() }).await;
    let m = manager(&dir);
    let id = add(&m, &url);
    assert_file(&finished(&m, id).await, &body);
    assert!(stats.refused.load(Ordering::SeqCst) > 0, "limit was never hit");
}

#[tokio::test(flavor = "multi_thread")]
async fn learned_connection_limit_is_used_by_the_next_download() {
    let dir = temp_dir("learnedlimit");
    let body = data(8 << 20);
    let (url, stats) =
        serve(body.clone(), Opts { max_conns: Some(2), delay: Duration::from_millis(1), ..Default::default() }).await;
    let m = manager(&dir);
    let first = add(&m, &url);
    assert_file(&finished(&m, first).await, &body);
    let refused_first = stats.refused.load(Ordering::SeqCst);
    assert!(refused_first >= 2, "limit was not learned: {refused_first} refusals");

    let second = add(&m, &url);
    assert_file(&finished(&m, second).await, &body);
    let refused_second = stats.refused.load(Ordering::SeqCst) - refused_first;
    assert!(refused_second < refused_first, "second download was refused {refused_second} times, first {refused_first}");
}

#[tokio::test(flavor = "multi_thread")]
async fn resumes_after_restart_of_the_manager() {
    let dir = temp_dir("resume");
    let body = data(16 << 20);
    let (url, stats) = serve(body.clone(), Opts { delay: Duration::from_millis(8), ..Default::default() }).await;
    let id = {
        let m = manager(&dir);
        let id = add(&m, &url);
        wait_for(&m, id, Duration::from_secs(60), |d| d.downloaded > 4 << 20).await;
        m.pause(id);
        let info = wait_for(&m, id, Duration::from_secs(10), |d| d.state == State::Paused).await;
        assert!(info.downloaded < body.len() as u64);
        id
    };
    // A fresh manager reads the saved segments from the database.
    let m = manager(&dir);
    m.resume(id);
    assert_file(&finished(&m, id).await, &body);
    let sent = stats.bytes_sent.load(Ordering::SeqCst);
    assert!(sent < (body.len() as u64) * 12 / 10, "restarted instead of resuming: sent {sent}");
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupted_download_continues_on_next_start() {
    let dir = temp_dir("shutdown");
    let body = data(8 << 20);
    let (url, _) = serve(body.clone(), Opts { delay: Duration::from_millis(8), ..Default::default() }).await;
    let id = {
        let m = manager(&dir);
        let id = add(&m, &url);
        wait_for(&m, id, Duration::from_secs(60), |d| d.downloaded > 1 << 20).await;
        m.shutdown().await;
        id
    };
    let m = manager(&dir);
    assert_file(&finished(&m, id).await, &body);
}

#[tokio::test(flavor = "multi_thread")]
async fn same_name_gets_a_new_file() {
    let dir = temp_dir("names");
    let body = data(100_000);
    let (url, _) = serve(body.clone(), Opts::default()).await;
    let m = manager(&dir);
    let a = finished(&m, add(&m, &url)).await;
    let b = finished(&m, add(&m, &url)).await;
    assert_file(&a, &body);
    assert_file(&b, &body);
    assert_eq!(b.file_name, "test file (1).bin");
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_server_reports_an_error() {
    let dir = temp_dir("missing");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/x.bin", listener.local_addr().unwrap());
    drop(listener);
    let m = manager(&dir);
    let id = add(&m, &url);
    let info = wait_for(&m, id, Duration::from_secs(60), |d| d.state == State::Error).await;
    assert!(info.error.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn silent_server_does_not_hang_the_download() {
    let dir = temp_dir("silent");
    let body = data(6 << 20);
    let (url, _) =
        serve(body.clone(), Opts { silent: Some((2, 5)), delay: Duration::from_millis(1), ..Default::default() }).await;
    let m = manager(&dir);
    let id = add(&m, &url);
    // Extra connections never get an answer; the first connection must take their work over.
    assert_file(&finished(&m, id).await, &body);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_be_used_from_a_thread_without_runtime() {
    // Tauri runs synchronous commands on the UI thread, which has no Tokio context.
    let dir = temp_dir("thread");
    let body = data(2 << 20);
    let (url, _) = serve(body.clone(), Opts::default()).await;
    let m = Arc::new(manager(&dir));
    let (m2, u) = (m.clone(), url.clone());
    let id = std::thread::spawn(move || {
        let id = add(&m2, &u);
        m2.pause(id);
        m2.resume(id);
        id
    })
    .join()
    .unwrap();
    assert_file(&finished(&m, id).await, &body);
}

#[tokio::test(flavor = "multi_thread")]
async fn reports_working_connections_under_a_limit() {
    let dir = temp_dir("conncount");
    let body = data(8 << 20);
    let (url, _) =
        serve(body.clone(), Opts { max_conns: Some(2), delay: Duration::from_millis(4), ..Default::default() }).await;
    let m = manager(&dir);
    let id = add(&m, &url);
    let mut seen = Vec::new();
    let info = loop {
        let d = m.list().into_iter().find(|d| d.id == id).unwrap();
        if matches!(d.state, State::Completed | State::Error) {
            break d;
        }
        if d.downloaded > 0 {
            seen.push(d.connections);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_file(&info, &body);
    let busy = seen.iter().filter(|&&c| c >= 1).count();
    assert!(busy * 10 >= seen.len() * 8, "connection count mostly zero: {seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn retries_without_a_refused_browser_user_agent() {
    let dir = temp_dir("ua");
    let body = data(3 << 20);
    let (url, _) = serve(body.clone(), Opts { reject_browser_ua: true, ..Default::default() }).await;
    let m = manager(&dir);
    let headers = vec![
        ("User-Agent".to_string(), "Mozilla/5.0 (Windows NT 10.0) Chrome/142".to_string()),
        ("Referer".to_string(), "https://example.com/".to_string()),
    ];
    let id = m.add(AddRequest { url, headers, start: true, ..Default::default() }).unwrap();
    assert_file(&finished(&m, id).await, &body);
}

#[tokio::test(flavor = "multi_thread")]
async fn speed_limit_applies_to_all_connections() {
    let dir = temp_dir("speedlimit");
    let body = data(1 << 20);
    let (url, _) = serve(body.clone(), Opts::default()).await;
    let m = manager(&dir);
    let mut s = m.settings();
    s.speed_limit_on = true;
    s.speed_limit_kb = 256;
    m.set_settings(s).unwrap();
    let started = Instant::now();
    let id = add(&m, &url);
    assert_file(&finished(&m, id).await, &body);
    let secs = started.elapsed().as_secs_f64();
    assert!(secs > 3.0, "1 MiB at 256 KB/s took only {secs:.1}s");
}

#[tokio::test(flavor = "multi_thread")]
async fn download_later_waits_for_the_queue() {
    let dir = temp_dir("queue");
    let body = data(200_000);
    let (url, _) = serve(body.clone(), Opts::default()).await;
    let m = manager(&dir);
    let id = m.add(AddRequest { url, start: false, ..Default::default() }).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let d = m.list().into_iter().find(|d| d.id == id).unwrap();
    assert_eq!((d.state, d.later), (State::Paused, true));
    m.start_queue(0);
    assert_file(&finished(&m, id).await, &body);
    assert!(!m.queue_busy(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_downloads_one_at_a_time() {
    let dir = temp_dir("queue1");
    let body = data(1 << 20);
    let (url, _) = serve(body.clone(), Opts { delay: Duration::from_millis(15), ..Default::default() }).await;
    let m = manager(&dir);
    let mut s = m.settings();
    s.connections = 1;
    m.set_settings(s).unwrap();
    // Like a season added by the series downloader: all in the queue at once.
    let ids: Vec<i64> = (0..3)
        .map(|_| m.add(AddRequest { url: url.clone(), start: true, queue: true, ..Default::default() }).unwrap())
        .collect();
    let mut most = 0;
    loop {
        let list = m.list();
        most = most.max(list.iter().filter(|d| d.state == State::Downloading).count());
        if list.iter().all(|d| d.state == State::Completed) {
            break;
        }
        assert!(list.iter().all(|d| d.state != State::Error), "{list:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(most, 1, "queue ran {most} downloads at once");
    assert_eq!(ids.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_runs_different_servers_side_by_side() {
    let dir = temp_dir("queue2");
    let body = data(1 << 20);
    let (url, _) = serve(body.clone(), Opts { delay: Duration::from_millis(15), ..Default::default() }).await;
    // The same local server under two names counts as two servers.
    let other = url.replace("127.0.0.1", "localhost");
    let m = manager(&dir);
    let mut s = m.settings();
    s.connections = 1;
    m.set_settings(s).unwrap();
    for u in [&url, &url, &other, &other] {
        m.add(AddRequest { url: u.clone(), start: true, queue: true, ..Default::default() }).unwrap();
    }
    let mut most = 0;
    loop {
        let list = m.list();
        most = most.max(list.iter().filter(|d| d.state == State::Downloading).count());
        if list.iter().all(|d| d.state == State::Completed) {
            break;
        }
        assert!(list.iter().all(|d| d.state != State::Error), "{list:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(most, 2, "one download per server at a time expected, saw {most}");
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_connection_is_taken_over_at_the_end() {
    let dir = temp_dir("slowconn");
    let body = data(8 << 20);
    // The first connection (the probe's) trickles at about 80 KB/s, the others are fast.
    let opts = Opts { delay: Duration::from_millis(1), slow: Some((1, Duration::from_millis(200))), ..Default::default() };
    let (url, _) = serve(body.clone(), opts).await;
    let m = manager(&dir);
    let started = Instant::now();
    let id = add(&m, &url);
    let info = finished(&m, id).await;
    assert_file(&info, &body);
    // Without taking over, the slow connection alone needs 13+ s for its last megabyte.
    assert!(started.elapsed() < Duration::from_secs(8), "took {:?}", started.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
async fn finished_file_gets_mark_of_the_web() {
    let dir = temp_dir("motw");
    let body = data(1 << 20);
    let (url, _) = serve(body.clone(), Opts::default()).await;
    let m = manager(&dir);
    let headers = vec![("Referer".to_string(), "https://example.com/page".to_string())];
    let id = m.add(AddRequest { url: url.clone(), headers, start: true, ..Default::default() }).unwrap();
    let info = finished(&m, id).await;
    assert_file(&info, &body);
    let stream = format!("{}:Zone.Identifier", Path::new(&info.dir).join(&info.file_name).display());
    let mark = std::fs::read_to_string(stream).expect("Zone.Identifier stream");
    assert_eq!(mark, format!("[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://example.com/page\r\nHostUrl={url}\r\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn web_page_instead_of_file_is_an_error() {
    let dir = temp_dir("webpage");
    let (url, _) = serve(data(64 * 1024), Opts { html: true, ..Default::default() }).await;
    let m = manager(&dir);
    let id = add(&m, &url);
    let info = finished(&m, id).await;
    assert_eq!(info.state, State::Error);
    assert!(info.error.as_deref().unwrap_or("").contains("web page"), "error: {:?}", info.error);
}

#[tokio::test(flavor = "multi_thread")]
async fn file_date_comes_from_server() {
    let dir = temp_dir("filedate");
    let body = data(256 * 1024);
    let (url, _) = serve(body.clone(), Opts { last_modified: Some("Sun, 09 Sep 2001 01:46:40 GMT"), ..Default::default() }).await;
    let m = manager(&dir);
    let id = add(&m, &url);
    let info = finished(&m, id).await;
    assert_file(&info, &body);
    let modified = std::fs::metadata(Path::new(&info.dir).join(&info.file_name)).unwrap().modified().unwrap();
    assert_eq!(modified.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(), 1_000_000_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn refreshed_address_continues_download_and_duplicates_are_found() {
    let dir = temp_dir("newaddress");
    let body = data(512 * 1024);
    let (expired, _) = serve(data(1024), Opts { html: true, ..Default::default() }).await;
    let (fresh, _) = serve(body.clone(), Opts::default()).await;
    let m = manager(&dir);
    let id = add(&m, &expired);
    assert_eq!(m.find_duplicate(&expired, "").map(|d| d.id), Some(id));
    assert!(m.find_duplicate(&fresh, "").is_none());
    assert_eq!(finished(&m, id).await.state, State::Error);

    // Nothing waits yet: a taken-over download is a new one.
    assert_eq!(m.take_address(&fresh, &[], "test file.bin", None), None);
    assert_eq!(m.await_address(id), Some(String::new()));
    assert!(m.list().iter().any(|d| d.id == id && d.awaiting));
    // Another file does not match.
    assert_eq!(m.take_address(&fresh, &[], "other.zip", Some(1)), None);
    assert_eq!(m.take_address(&fresh, &[], "test file (1).bin", None), Some(id));
    let info = finished(&m, id).await;
    assert!(!info.awaiting);
    assert_file(&info, &body);
}

#[tokio::test(flavor = "multi_thread")]
async fn each_queue_has_its_own_limit() {
    let dir = temp_dir("queues");
    let body = data(1 << 20);
    let (url, _) = serve(body.clone(), Opts { delay: Duration::from_millis(15), ..Default::default() }).await;
    let m = manager(&dir);
    let mut s = m.settings();
    s.connections = 1;
    s.queues = vec![engine::Queue { id: 1, name: "Night".into(), schedule: Default::default(), concurrent: 1 }];
    m.set_settings(s).unwrap();
    let ids: Vec<i64> = (0..4).map(|_| m.add(AddRequest { url: url.clone(), start: false, ..Default::default() }).unwrap()).collect();
    m.set_queue(&ids[2..], Some(1));
    assert!(m.list().iter().filter(|d| ids[2..].contains(&d.id)).all(|d| d.later && d.queue == 1));
    // Starting one queue leaves the other alone.
    assert_eq!(m.start_queue(1), 2);
    assert!(!m.queue_busy(0) && m.queue_busy(1));
    m.start_queue(0);
    let mut most = 0;
    loop {
        let list = m.list();
        most = most.max(list.iter().filter(|d| d.state == State::Downloading).count());
        if list.iter().all(|d| d.state == State::Completed) {
            break;
        }
        assert!(list.iter().all(|d| d.state != State::Error), "{list:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // One per queue from the same server: two at a time.
    assert_eq!(most, 2, "ran {most} downloads at once");

    // Deleting a queue moves its downloads to the main queue.
    let mut s = m.settings();
    s.queues.clear();
    m.set_settings(s).unwrap();
    assert!(m.list().iter().all(|d| d.queue == 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn site_folder_wins_over_category_folder() {
    let dir = temp_dir("sitefolder");
    let m = manager(&dir);
    let mut s = m.settings();
    let target = dir.join("from-site").to_string_lossy().into_owned();
    s.site_folders = vec![engine::SiteFolder { site: "example.com".into(), dir: target.clone() }];
    m.set_settings(s).unwrap();
    let headers = vec![("Referer".to_string(), "https://www.example.com/page".to_string())];
    let a = m.add(AddRequest { url: "http://127.0.0.1:9/a.zip".into(), headers, start: false, ..Default::default() }).unwrap();
    let b = m.add(AddRequest { url: "http://127.0.0.1:9/b.zip".into(), start: false, ..Default::default() }).unwrap();
    let list = m.list();
    assert_eq!(list.iter().find(|d| d.id == a).unwrap().dir, target);
    assert!(list.iter().find(|d| d.id == b).unwrap().dir.ends_with("Compressed"));
    assert_eq!(list.iter().find(|d| d.id == a).unwrap().page, "https://www.example.com/page");
}

/// A web page with the given HTML (the page a file's link came from).
async fn serve_page(html: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/episode/12", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let html = html.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let head = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", html.len());
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(html.as_bytes()).await;
            });
        }
    });
    url
}

fn add_from_page(m: &Manager, url: &str, page: &str) -> i64 {
    let headers = vec![("Referer".to_string(), page.to_string())];
    m.add(AddRequest { url: url.into(), headers, start: true, ..Default::default() }).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn expired_link_continues_from_the_new_one_on_its_page() {
    let dir = temp_dir("relink");
    let body = data(4 << 20);
    // The old link stops working after a few requests, with part of the file on disk.
    let (old, _) = serve(body.clone(), Opts { forbid_after: Some(3), delay: Duration::from_millis(2), ..Default::default() }).await;
    let (other, _) = serve(data(1 << 20), Opts::default()).await;
    let (fresh, _) = serve(body.clone(), Opts::default()).await;
    // Another file of the same name comes first on the page: its size gives it away.
    let page = serve_page(format!(r#"<a href="{other}">other</a> <a href="{fresh}">download</a>"#)).await;
    let m = manager(&dir);
    let id = add_from_page(&m, &old, &page);
    let info = wait_for(&m, id, Duration::from_secs(60), |d| d.state == State::Completed).await;
    assert_file(&info, &body);
    assert_eq!(info.url, fresh);
}

#[tokio::test(flavor = "multi_thread")]
async fn expired_link_without_the_same_file_on_its_page_stays_failed() {
    let dir = temp_dir("relinknone");
    let body = data(4 << 20);
    let (old, _) = serve(body.clone(), Opts { forbid_after: Some(3), delay: Duration::from_millis(2), ..Default::default() }).await;
    let (other, _) = serve(data(1 << 20), Opts::default()).await;
    let page = serve_page(format!(r#"<a href="{other}">other</a>"#)).await;
    let m = manager(&dir);
    let id = add_from_page(&m, &old, &page);
    let info = wait_for(&m, id, Duration::from_secs(60), |d| d.error.as_deref().is_some_and(|e| e.contains("no new address"))).await;
    assert_eq!(info.state, State::Error);
    assert_eq!(info.url, old);
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn add_with_checksum(m: &Manager, url: &str, checksum: &str) -> i64 {
    m.add(AddRequest { url: url.into(), start: true, checksum: Some(checksum.into()), ..Default::default() }).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn checksum_given_by_the_user_must_match() {
    let dir = temp_dir("checksum");
    let body = data(3 << 20);
    let (url, _) = serve(body.clone(), Opts::default()).await;
    let m = manager(&dir);
    assert!(m.add(AddRequest { url: url.clone(), checksum: Some("md5:abc".into()), ..Default::default() }).is_err());

    let good = add_with_checksum(&m, &url, &format!("SHA-256: {}", sha256_hex(&body)));
    assert_file(&finished(&m, good).await, &body);

    let bad = add_with_checksum(&m, &url, &sha256_hex(b"something else"));
    let info = finished(&m, bad).await;
    assert_eq!(info.state, State::Error);
    assert!(info.error.as_deref().unwrap_or("").contains("does not match"), "{:?}", info.error);
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_checksum_from_the_server_is_only_a_warning() {
    let dir = temp_dir("serverchecksum");
    let body = data(1 << 20);
    // MD5 of "abc", not of the file.
    let (url, _) = serve(body.clone(), Opts { extra: "Content-MD5: kAFQmDzST7DWlj99KOF/cg==\r\n", ..Default::default() }).await;
    let m = manager(&dir);
    let info = finished(&m, add(&m, &url)).await;
    assert_file(&info, &body);
    assert!(info.error.as_deref().unwrap_or("").starts_with("Warning"), "{:?}", info.error);
}
