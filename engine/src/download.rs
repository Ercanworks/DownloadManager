//! One download run: probing, multi-connection fetching with dynamic segment
//! splitting, retries and finalising the file.
//!
//! The first connection asks for `bytes=0-`. Every other connection takes over the
//! second half of the largest unfinished segment, and a connection that finishes
//! its segment does the same, so all connections stay busy until the end.

use std::error::Error as _;
use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::header::{CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::filename;
use crate::types::Seg;

/// A segment is split only if at least this much is left (each half >= 512 KiB).
const MIN_SPLIT: u64 = 1 << 20;
/// Default limit for waiting on response headers or the next body chunk.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// A connection's speed is measured over windows of this length.
const SPEED_WINDOW: Duration = Duration::from_secs(2);
/// A free connection takes a part over when its owner would need this many times longer
/// than the fastest connection for the rest of it.
const SLOW_FACTOR: f64 = 4.0;
/// ...and only when that saves at least this long.
const MIN_SAVING: Duration = Duration::from_secs(3);
/// Consecutive failures without progress before a connection gives up.
const MAX_FAILS: u32 = 8;
/// Fresh connections started when every connection has given up but work is left.
const MAX_RESPAWNS: u32 = 2;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy)]
struct Part {
    seg: Seg,
    /// Connection currently responsible for this part.
    owner: Option<u32>,
    /// The owner is failing and retrying; another connection may take over.
    stalled: bool,
    /// Bytes per second of the current owner over its last full window (0 = not measured yet).
    speed: f64,
    /// Start of the current measuring window and the bytes received in it.
    window: (Instant, u64),
    /// Since the current owner took the part: when, and the bytes received.
    owned: (Instant, u64),
}

impl Part {
    fn new(seg: Seg, owner: Option<u32>) -> Part {
        Part { seg, owner, stalled: false, speed: 0.0, window: (Instant::now(), 0), owned: (Instant::now(), 0) }
    }

    fn finished(&self) -> bool {
        self.seg.pos >= self.seg.end
    }

    /// Hands the part to `me` with a fresh speed measurement.
    fn take(&mut self, me: u32) {
        self.owner = Some(me);
        self.stalled = false;
        self.speed = 0.0;
        self.window = (Instant::now(), 0);
        self.owned = (Instant::now(), 0);
    }

    fn received(&mut self, n: u64) {
        self.window.1 += n;
        self.owned.1 += n;
        let elapsed = self.window.0.elapsed();
        if elapsed >= SPEED_WINDOW {
            self.speed = self.window.1 as f64 / elapsed.as_secs_f64();
            self.window = (Instant::now(), 0);
        } else if self.finished() {
            // Fast parts often finish within one window: keep their speed for comparison.
            self.speed = self.owned.1 as f64 / self.owned.0.elapsed().as_secs_f64().max(0.001);
        }
    }
}

/// State shared by the connections of one run (also read by the manager's ticker).
pub(crate) struct Shared {
    parts: Mutex<Vec<Part>>,
    pub file: File,
    pub total: Option<u64>,
    resumable: bool,
    conn_limit: AtomicUsize,
    next_worker: AtomicU32,
    /// The server's Last-Modified, given to the finished file (IDM's "file date from server").
    modified: Mutex<Option<std::time::SystemTime>>,
}

impl Shared {
    fn note_modified(&self, resp: &Response) {
        let date = resp.headers().get(LAST_MODIFIED).and_then(|v| v.to_str().ok()).and_then(|v| httpdate::parse_http_date(v).ok());
        if date.is_some() {
            *lock(&self.modified) = date;
        }
    }

    pub fn segments(&self) -> Vec<Seg> {
        lock(&self.parts).iter().map(|p| p.seg).collect()
    }

    pub fn downloaded(&self) -> u64 {
        lock(&self.parts).iter().map(|p| p.seg.done()).sum()
    }

    /// Per segment: a connection is receiving data for it right now.
    pub fn active_flags(&self) -> Vec<bool> {
        lock(&self.parts).iter().map(|p| p.owner.is_some() && !p.stalled).collect()
    }

    pub fn connections(&self) -> usize {
        lock(&self.parts).iter().filter(|p| p.owner.is_some() && !p.stalled).count()
    }

    fn complete(&self) -> bool {
        lock(&self.parts).iter().all(|p| p.seg.pos >= p.seg.end)
    }
}

pub(crate) struct Job {
    pub client: Client,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub validator: Option<String>,
    /// The checksum the finished file is checked against (`checksum.rs`).
    pub checksum: Option<String>,
    pub connections: usize,
    pub cancel: CancellationToken,
    pub timeout: Duration,
    /// Set once the server refused the browser's User-Agent.
    pub drop_user_agent: std::sync::atomic::AtomicBool,
    pub limiter: Arc<crate::limit::Limiter>,
    /// Connection limits learned per server, shared by all downloads.
    pub hosts: Arc<crate::hosts::HostLimits>,
}

impl Job {
    /// The user's number of connections, or fewer if the server is known to allow fewer.
    fn connection_limit(&self) -> usize {
        let n = self.connections.max(1);
        self.hosts.cap(&self.url).map_or(n, |cap| n.min(cap))
    }
}

pub(crate) struct Start {
    pub dir: PathBuf,
    pub file_name: String,
    pub name_fixed: bool,
    pub started: bool,
    pub resumable: bool,
    pub total: Option<u64>,
    pub segs: Vec<Seg>,
}

/// Facts learned from the server, reported once before data starts flowing.
pub(crate) struct Ready {
    pub file_name: String,
    pub total: Option<u64>,
    pub resumable: bool,
    pub validator: Option<String>,
    /// The whole file's checksum the server announced.
    pub checksum: Option<String>,
}

pub(crate) enum Outcome {
    /// `warning`: the server's own checksum did not match (the file is kept).
    Completed { file_name: String, total: u64, warning: Option<String> },
    Cancelled,
    Failed(String),
}

enum Fail {
    Cancelled,
    /// Retrying will not help.
    Fatal(String),
    /// Network trouble; worth retrying.
    Retry(String),
    /// HTTP error status.
    Status(StatusCode),
    /// Another connection took the part over.
    Lost,
}

impl Fail {
    fn message(&self) -> String {
        match self {
            Fail::Cancelled => "Cancelled".into(),
            Fail::Fatal(m) | Fail::Retry(m) => m.clone(),
            Fail::Status(s) => format!("Server responded with HTTP {}", s.as_u16()),
            Fail::Lost => "Taken over by another connection".into(),
        }
    }
}

/// Everything a connection needs.
struct Ctx {
    job: Arc<Job>,
    shared: Arc<Shared>,
    validator: Option<String>,
    /// Child of the job token: cancelled on user cancel or on a fatal error.
    token: CancellationToken,
}

pub(crate) async fn run(job: Arc<Job>, start: Start, on_ready: impl FnOnce(Ready, Arc<Shared>)) -> Outcome {
    match run_inner(job, start, on_ready).await {
        Ok(outcome) => outcome,
        Err(Fail::Cancelled) => Outcome::Cancelled,
        Err(e) => Outcome::Failed(e.message()),
    }
}

async fn run_inner(job: Arc<Job>, start: Start, on_ready: impl FnOnce(Ready, Arc<Shared>)) -> Result<Outcome, Fail> {
    let existing = if start.started && start.resumable && start.total.is_some() && !start.segs.is_empty() {
        open_existing(&start)
    } else {
        None
    };

    let (shared, file_name, validator, first, announced) = match existing {
        Some(file) => {
            let parts = compact(&start.segs).into_iter().map(|seg| Part::new(seg, None)).collect();
            let shared = Shared {
                parts: Mutex::new(parts),
                file,
                total: start.total,
                resumable: true,
                conn_limit: AtomicUsize::new(job.connection_limit()),
                next_worker: AtomicU32::new(0),
                modified: Mutex::new(None),
            };
            (shared, start.file_name.clone(), job.validator.clone(), None, None)
        }
        None => {
            let (shared, name, validator, resp) = probe(&job, &start).await?;
            // Only an answer that is the whole file announces the whole file's checksum.
            let whole = resp.status() == StatusCode::OK || content_range(&resp).is_some_and(|(a, b, t)| a == 0 && Some(b + 1) == t);
            let announced = if whole { crate::checksum::from_response(&resp) } else { None };
            (shared, name, validator, Some(resp), announced)
        }
    };
    let checksum = job.checksum.clone().or_else(|| announced.clone());

    let shared = Arc::new(shared);
    on_ready(
        Ready {
            file_name: file_name.clone(),
            total: shared.total,
            resumable: shared.resumable,
            validator: validator.clone(),
            checksum: announced,
        },
        shared.clone(),
    );

    // Sparse part files take space only as data arrives: without this check a full drive
    // shows up as a write error in the middle of the download.
    if let Some(total) = shared.total {
        let need = total.saturating_sub(shared.downloaded());
        if let Some(free) = free_space(&start.dir).filter(|&f| f < need) {
            return Err(Fail::Fatal(format!(
                "Not enough disk space: {} more is needed, {} is free on this drive",
                size_text(need),
                size_text(free)
            )));
        }
    }

    let referrer = job.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("referer")).map(|(_, v)| v.clone()).unwrap_or_default();
    let host_url = job.url.clone();
    let ctx = Arc::new(Ctx { token: job.cancel.child_token(), job, shared: shared.clone(), validator });
    let result = fetch_all(ctx, first).await;
    let _ = shared.file.sync_data();
    result?;

    let total = shared.total.unwrap_or_else(|| shared.downloaded());
    if shared.downloaded() != total {
        return Err(Fail::Fatal("Downloaded size does not match the file size".into()));
    }
    // A restarted non-resumable stream may have left bytes past the real end.
    shared.file.set_len(total).map_err(|e| Fail::Fatal(format!("Cannot write file: {e}")))?;
    let mut warning = None;
    if let Some(expected) = checksum {
        let part = filename::part_path(&start.dir, &file_name);
        let checked = tokio::task::spawn_blocking(move || crate::checksum::verify(&part, &expected).map_err(|e| (e, expected)))
            .await
            .map_err(|e| Fail::Fatal(format!("Internal error: {e}")))?;
        match checked {
            Ok(()) => {}
            Err((e, expected)) if expected.starts_with(crate::checksum::SERVER) => {
                warning = Some(format!("Warning: the server's {e}; the file was kept"));
            }
            Err((e, _)) => return Err(Fail::Fatal(format!("The file is damaged: {e}. Use Restart."))),
        }
    }
    let final_name = filename::unique_final(&start.dir, &file_name);
    std::fs::rename(filename::part_path(&start.dir, &file_name), start.dir.join(&final_name))
        .map_err(|e| Fail::Fatal(format!("Cannot rename finished file: {e}")))?;
    filename::mark_of_the_web(&start.dir.join(&final_name), &host_url, &referrer);
    // After the mark: writing its stream changes the file's date.
    if let Some(date) = *lock(&shared.modified) {
        let _ = File::options().write(true).open(start.dir.join(&final_name)).and_then(|f| f.set_modified(date));
    }
    Ok(Outcome::Completed { file_name: final_name, total, warning })
}

/// Opens the part file of an interrupted resumable download, if it is intact.
fn open_existing(start: &Start) -> Option<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(filename::part_path(&start.dir, &start.file_name))
        .ok()?;
    (file.metadata().ok()?.len() == start.total?).then_some(file)
}

/// Sorts segments and merges a finished one with the one that follows it.
fn compact(segs: &[Seg]) -> Vec<Seg> {
    let mut sorted = segs.to_vec();
    sorted.sort_by_key(|s| s.start);
    let mut out: Vec<Seg> = Vec::with_capacity(sorted.len());
    for mut s in sorted {
        s.pos = s.pos.clamp(s.start, s.end);
        match out.last_mut() {
            Some(prev) if prev.pos == prev.end && prev.end == s.start => {
                prev.end = s.end;
                prev.pos = s.pos;
            }
            _ => out.push(s),
        }
    }
    out
}

/// First request (`bytes=0-`): learns size, range support and name, and creates the part file.
async fn probe(job: &Arc<Job>, start: &Start) -> Result<(Shared, String, Option<String>, Response), Fail> {
    let mut fails = 0;
    let resp = loop {
        let result = send(request(job).header(RANGE, "bytes=0-"), &job.cancel, job.timeout).await.and_then(|r| {
            if r.status().is_success() { Ok(r) } else { Err(Fail::Status(r.status())) }
        });
        match result {
            Ok(r) => break r,
            Err(Fail::Retry(_)) if drop_user_agent(job) => continue,
            Err(Fail::Retry(_)) if fails < 3 => {}
            Err(Fail::Status(s)) if retryable_status(s) && fails < 3 => {}
            Err(e) => return Err(e),
        }
        fails += 1;
        backoff(fails, &job.cancel).await?;
    };

    let (total, resumable) = if resp.status() == StatusCode::PARTIAL_CONTENT {
        match content_range(&resp) {
            Some((0, _, Some(total))) => (Some(total), true),
            _ => (None, false),
        }
    } else {
        (resp.content_length(), false)
    };
    let validator = if resumable { validator_of(&resp) } else { None };

    // An expired or login-only link often answers with a web page instead of the file.
    if is_web_page(&resp) && !filename::is_page_name(&start.file_name) {
        return Err(Fail::Fatal(WEB_PAGE.into()));
    }

    let (name, file) = if start.started {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(filename::part_path(&start.dir, &start.file_name))
            .map_err(|e| Fail::Fatal(format!("Cannot create file: {e}")))?;
        (start.file_name.clone(), file)
    } else {
        let wanted = if start.name_fixed { start.file_name.clone() } else { filename::from_response(&resp) };
        filename::reserve(&start.dir, &wanted).map_err(|e| Fail::Fatal(format!("Cannot create file: {e}")))?
    };
    if let Some(t) = total {
        make_sparse(&file);
        file.set_len(t).map_err(|e| Fail::Fatal(format!("Cannot allocate file: {e}")))?;
    }

    let shared = Shared {
        parts: Mutex::new(vec![Part::new(Seg { start: 0, end: total.unwrap_or(u64::MAX), pos: 0 }, Some(0))]),
        file,
        total,
        resumable,
        conn_limit: AtomicUsize::new(if resumable { job.connection_limit() } else { 1 }),
        next_worker: AtomicU32::new(0),
        modified: Mutex::new(None),
    };
    shared.note_modified(&resp);
    Ok((shared, name, validator, resp))
}

pub(crate) const WEB_PAGE: &str =
    "The server sent a web page instead of the file. The link may have expired or need a login: use Refresh download address.";

/// The response is an HTML page (Content-Type text/html or application/xhtml+xml).
pub(crate) fn is_web_page(resp: &Response) -> bool {
    let ctype = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    let mime = ctype.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    mime == "text/html" || mime == "application/xhtml+xml"
}

/// Free bytes for the current user on the drive of `dir` (None if unknown).
#[cfg(windows)]
fn free_space(dir: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut free = 0u64;
    // SAFETY: NUL-terminated path; the other outputs are optional.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
    };
    (ok != 0).then_some(free)
}

#[cfg(not(windows))]
fn free_space(_dir: &std::path::Path) -> Option<u64> {
    None
}

fn size_text(n: u64) -> String {
    let n = n as f64;
    if n >= 1024f64.powi(3) { format!("{:.2} GB", n / 1024f64.powi(3)) } else { format!("{:.1} MB", n / 1024f64.powi(2)) }
}

/// Without this, NTFS fills the gap with zeros on the first write far into the file
/// (about 1.7 s per 3 GB on an SSD), while that connection holds the parts lock.
/// File systems without sparse files (FAT32, exFAT) just ignore it.
#[cfg(windows)]
pub(crate) fn make_sparse(file: &File) {
    use std::os::windows::io::AsRawHandle;
    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    let mut returned = 0u32;
    // SAFETY: valid open handle, no input or output buffers.
    unsafe {
        windows_sys::Win32::System::IO::DeviceIoControl(
            file.as_raw_handle() as _,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        );
    }
}

#[cfg(not(windows))]
pub(crate) fn make_sparse(_file: &File) {}

/// Strong ETag, else Last-Modified (a weak ETag is not allowed in If-Range).
fn validator_of(resp: &Response) -> Option<String> {
    let header = |name| resp.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
    header(ETAG).filter(|e| !e.starts_with("W/")).or_else(|| header(LAST_MODIFIED))
}

/// `Content-Range: bytes start-end/total` (total is None for `*`).
fn content_range(resp: &Response) -> Option<(u64, u64, Option<u64>)> {
    let value = resp.headers().get(CONTENT_RANGE)?.to_str().ok()?;
    let (range, total) = value.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?, total.trim().parse().ok()))
}

fn retryable_status(s: StatusCode) -> bool {
    matches!(s.as_u16(), 408 | 425 | 429) || s.is_server_error()
}

fn request(job: &Job) -> RequestBuilder {
    let mut rb = job.client.get(&job.url);
    let drop_ua = job.drop_user_agent.load(Ordering::Relaxed);
    for (k, v) in &job.headers {
        if !(drop_ua && is_browser_header(k)) {
            rb = rb.header(k, v);
        }
    }
    rb
}

/// Headers copied from the browser that some servers and network filters do not accept
/// from a non-browser client: they cut the connection before answering.
pub(crate) fn is_browser_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("user-agent") || name.eq_ignore_ascii_case("referer")
}

/// When a connection dies before any answer, the next try goes without the browser's
/// User-Agent and Referer (cookies stay). Returns true if they were dropped just now.
fn drop_user_agent(job: &Job) -> bool {
    job.headers.iter().any(|(k, _)| is_browser_header(k)) && !job.drop_user_agent.swap(true, Ordering::Relaxed)
}

async fn send(rb: RequestBuilder, token: &CancellationToken, timeout: Duration) -> Result<Response, Fail> {
    tokio::select! {
        _ = token.cancelled() => Err(Fail::Cancelled),
        // A server that accepts the connection but never answers must not hang the connection.
        r = tokio::time::timeout(timeout, rb.send()) => match r {
            Err(_) => Err(Fail::Retry("The server did not respond".into())),
            Ok(r) => r.map_err(|e| Fail::Retry(describe(&e))),
        },
    }
}

/// reqwest's own message plus its causes ("error sending request: connection refused").
pub(crate) fn describe(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "Connection timed out".into();
    }
    let mut msg = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        msg = format!("{msg}: {s}");
        source = s.source();
    }
    msg
}

async fn backoff(fails: u32, token: &CancellationToken) -> Result<(), Fail> {
    let secs = 1u64 << fails.saturating_sub(1).min(5);
    tokio::select! {
        _ = token.cancelled() => Err(Fail::Cancelled),
        _ = tokio::time::sleep(Duration::from_secs(secs.min(30))) => Ok(()),
    }
}

async fn fetch_all(ctx: Arc<Ctx>, mut first: Option<Response>) -> Result<(), Fail> {
    let mut set = JoinSet::new();
    for i in 0..ctx.shared.conn_limit.load(Ordering::Relaxed) {
        // Worker ids start at 0; the probe's part is already owned by worker 0.
        let me = ctx.shared.next_worker.fetch_add(1, Ordering::Relaxed);
        let initial = if i == 0 { first.take().map(|r| (0, r)) } else { None };
        set.spawn(worker(ctx.clone(), me, initial));
    }
    let mut fatal: Option<String> = None;
    let mut last_error: Option<String> = None;
    let mut respawns = 0;
    loop {
        match set.join_next().await {
            Some(Ok(Ok(()))) | Some(Ok(Err(Fail::Cancelled))) | Some(Ok(Err(Fail::Lost))) => {}
            Some(Ok(Err(Fail::Fatal(m)))) => {
                if fatal.is_none() {
                    fatal = Some(m);
                    ctx.token.cancel();
                }
            }
            Some(Ok(Err(e))) => last_error = Some(e.message()),
            Some(Err(e)) => {
                fatal.get_or_insert_with(|| format!("Internal error: {e}"));
                ctx.token.cancel();
            }
            None => {
                let work_left = !ctx.shared.complete();
                if work_left && fatal.is_none() && !ctx.token.is_cancelled() && respawns < MAX_RESPAWNS {
                    respawns += 1;
                    let me = ctx.shared.next_worker.fetch_add(1, Ordering::Relaxed);
                    set.spawn(worker(ctx.clone(), me, None));
                    continue;
                }
                break;
            }
        }
    }
    if ctx.job.cancel.is_cancelled() {
        return Err(Fail::Cancelled);
    }
    if let Some(m) = fatal {
        return Err(Fail::Fatal(m));
    }
    if !ctx.shared.complete() {
        return Err(Fail::Retry(last_error.unwrap_or_else(|| "Download stopped unexpectedly".into())));
    }
    Ok(())
}

enum Pick {
    Part(usize),
    /// Unfinished parts exist but all are in healthy hands.
    Wait,
    Done,
}

/// Picks work for connection `me`: an unowned unfinished part, else the second half
/// of the largest part being downloaded, else a part whose connection is stuck.
fn next_job(shared: &Shared, me: u32) -> Pick {
    let mut parts = lock(&shared.parts);
    if let Some(i) = parts.iter().position(|p| p.owner.is_none() && !p.finished()) {
        parts[i].take(me);
        return Pick::Part(i);
    }
    let owned = parts.iter().filter(|p| p.owner.is_some()).count();
    if shared.resumable && owned < shared.conn_limit.load(Ordering::Relaxed) {
        let largest = parts
            .iter()
            .enumerate()
            .filter(|(_, p)| p.owner.is_some())
            .map(|(i, p)| (i, p.seg.end - p.seg.pos))
            .max_by_key(|&(_, r)| r);
        if let Some((i, remaining)) = largest.filter(|&(_, r)| r >= MIN_SPLIT) {
            let mid = parts[i].seg.pos + remaining / 2;
            let end = parts[i].seg.end;
            parts[i].seg.end = mid;
            parts.push(Part::new(Seg { start: mid, end, pos: mid }, Some(me)));
            return Pick::Part(parts.len() - 1);
        }
    }
    // Take over from a connection that is failing (it notices and steps back).
    if let Some(i) = parts.iter().position(|p| p.stalled && !p.finished()) {
        parts[i].take(me);
        return Pick::Part(i);
    }
    // Take over from a connection that is far slower than the best one (the end of a download
    // otherwise waits for the slowest connection's last piece). Its owner notices and steps back.
    if shared.resumable {
        let best = parts.iter().map(|p| p.speed).fold(0.0, f64::max);
        let slow = parts.iter().position(|p| {
            let left = (p.seg.end - p.seg.pos) as f64;
            p.owner.is_some()
                && !p.finished()
                && p.speed > 0.0
                && p.speed * SLOW_FACTOR < best
                && left / p.speed - left / best > MIN_SAVING.as_secs_f64()
        });
        if let Some(i) = slow {
            parts[i].take(me);
            return Pick::Part(i);
        }
    }
    if parts.iter().all(Part::finished) { Pick::Done } else { Pick::Wait }
}

async fn worker(ctx: Arc<Ctx>, me: u32, mut first: Option<(usize, Response)>) -> Result<(), Fail> {
    loop {
        let (idx, resp) = match first.take() {
            Some((i, r)) => (i, Some(r)),
            None => match next_job(&ctx.shared, me) {
                Pick::Part(i) => (i, None),
                Pick::Done => return Ok(()),
                Pick::Wait => {
                    tokio::select! {
                        _ = ctx.token.cancelled() => return Err(Fail::Cancelled),
                        _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    }
                    continue;
                }
            },
        };
        let result = fetch_part(&ctx, me, idx, resp).await;
        {
            let mut parts = lock(&ctx.shared.parts);
            if parts[idx].owner == Some(me) {
                parts[idx].owner = None;
                parts[idx].stalled = false;
            }
        }
        match result {
            Ok(()) | Err(Fail::Lost) => {}
            Err(e) => return Err(e),
        }
    }
}

/// Lowers the connection limit after a server refused an extra connection.
fn retire(shared: &Shared) {
    let _ = shared.conn_limit.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_sub(1).max(1)));
}

async fn fetch_part(ctx: &Ctx, me: u32, idx: usize, mut resp: Option<Response>) -> Result<(), Fail> {
    let shared = &ctx.shared;
    let mut fails = 0u32;
    let mut last_pos = lock(&shared.parts)[idx].seg.pos;
    loop {
        let (pos, end) = {
            let parts = lock(&shared.parts);
            if parts[idx].owner != Some(me) {
                return Err(Fail::Lost);
            }
            (parts[idx].seg.pos, parts[idx].seg.end)
        };
        if pos >= end {
            return Ok(());
        }
        let opened = match resp.take() {
            Some(r) => Ok(r),
            None => open_range(ctx, pos, end).await,
        };
        let err = match opened {
            Ok(r) => match stream_into(ctx, me, idx, r).await {
                Ok(()) => {
                    let mut parts = lock(&shared.parts);
                    let seg = &mut parts[idx].seg;
                    if shared.total.is_none() {
                        seg.end = seg.pos; // unknown length: end of stream is end of file
                        return Ok(());
                    }
                    if seg.pos >= seg.end {
                        return Ok(());
                    }
                    Fail::Retry("Connection closed before the data was complete".into())
                }
                Err(e) => e,
            },
            Err(e) => e,
        };
        if matches!(err, Fail::Cancelled | Fail::Fatal(_) | Fail::Lost) {
            return Err(err);
        }
        if matches!(err, Fail::Retry(_)) && lock(&shared.parts)[idx].seg.pos == pos && drop_user_agent(&ctx.job) {
            continue;
        }

        let working = {
            let mut parts = lock(&shared.parts);
            if parts[idx].owner != Some(me) {
                return Err(Fail::Lost);
            }
            parts[idx].stalled = true; // another connection may take this part over
            let now = parts[idx].seg.pos;
            if now > last_pos {
                fails = 0;
                last_pos = now;
            }
            parts.iter().enumerate().filter(|(i, p)| *i != idx && p.owner.is_some() && !p.stalled).count()
        };
        let others_healthy = working > 0;
        fails += 1;
        match &err {
            // "Too many connections": step back at once instead of competing for the
            // server's few slots with the connections that are working.
            Fail::Status(s) if matches!(s.as_u16(), 429 | 503) && others_healthy => {
                ctx.job.hosts.refused(&ctx.job.url, working);
                retire(shared);
                return Err(err);
            }
            Fail::Status(s) if !retryable_status(*s) => {
                // Often a per-client connection limit: let the other connections finish the work.
                if others_healthy {
                    ctx.job.hosts.refused(&ctx.job.url, working);
                    retire(shared);
                    return Err(err);
                }
                if fails >= 2 {
                    return Err(Fail::Fatal(err.message()));
                }
            }
            _ => {
                if fails >= MAX_FAILS {
                    return Err(err);
                }
                if others_healthy && fails >= 3 {
                    retire(shared);
                    return Err(err);
                }
            }
        }
        if !shared.resumable {
            // The server cannot continue mid-file: start this stream over.
            lock(&shared.parts)[idx].seg.pos = 0;
            last_pos = 0;
        }
        backoff(fails, &ctx.token).await?;
    }
}

async fn open_range(ctx: &Ctx, pos: u64, end: u64) -> Result<Response, Fail> {
    let mut rb = request(&ctx.job);
    if ctx.shared.resumable {
        rb = rb.header(RANGE, format!("bytes={pos}-{}", end - 1));
        if let Some(v) = &ctx.validator {
            rb = rb.header(IF_RANGE, v);
        }
    }
    let resp = send(rb, &ctx.token, ctx.job.timeout).await?;
    let status = resp.status();
    if !ctx.shared.resumable {
        return if status.is_success() { Ok(resp) } else { Err(Fail::Status(status)) };
    }
    match status {
        StatusCode::PARTIAL_CONTENT => match content_range(&resp) {
            Some((_, _, Some(total))) if Some(total) != ctx.shared.total => {
                Err(Fail::Fatal("The file size changed on the server. Use Restart.".into()))
            }
            Some((start, _, _)) if start == pos => {
                ctx.shared.note_modified(&resp);
                Ok(resp)
            }
            _ => Err(Fail::Fatal("The server returned an unexpected byte range".into())),
        },
        // An expired link sends a login or "link expired" page instead of the rest of the file.
        StatusCode::OK if is_web_page(&resp) => Err(Fail::Fatal(WEB_PAGE.into())),
        StatusCode::OK => Err(Fail::Fatal(
            "The server no longer supports resuming or the file has changed. Use Restart.".into(),
        )),
        _ => Err(Fail::Status(status)),
    }
}

/// Writes the response body into the part until the part's (possibly shrinking)
/// end is reached, the stream ends or another connection has taken the part over.
async fn stream_into(ctx: &Ctx, me: u32, idx: usize, resp: Response) -> Result<(), Fail> {
    let mut stream = resp.bytes_stream();
    loop {
        let next = tokio::select! {
            _ = ctx.token.cancelled() => return Err(Fail::Cancelled),
            r = tokio::time::timeout(ctx.job.timeout, stream.next()) => r,
        };
        let chunk = match next {
            Err(_) => return Err(Fail::Retry("Connection timed out".into())),
            Ok(None) => return Ok(()),
            Ok(Some(Err(e))) => return Err(Fail::Retry(describe(&e))),
            Ok(Some(Ok(c))) => c,
        };
        let finished = {
            let mut parts = lock(&ctx.shared.parts);
            let part = &mut parts[idx];
            if part.owner != Some(me) {
                return Err(Fail::Lost);
            }
            let n = (chunk.len() as u64).min(part.seg.end - part.seg.pos) as usize;
            if n > 0 {
                write_all_at(&ctx.shared.file, &chunk[..n], part.seg.pos)
                    .map_err(|e| Fail::Fatal(format!("Cannot write to disk: {e}")))?;
                part.seg.pos += n as u64;
                part.stalled = false;
                part.received(n as u64);
            }
            part.finished()
        };
        if finished {
            return Ok(());
        }
        if !ctx.job.limiter.take(chunk.len(), &ctx.token).await {
            return Err(Fail::Cancelled);
        }
    }
}

pub(crate) fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(file, buf, offset)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(file, buf, offset)?;
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_merges_finished_neighbours() {
        let segs = [
            Seg { start: 10, end: 20, pos: 15 },
            Seg { start: 0, end: 10, pos: 10 },
            Seg { start: 20, end: 30, pos: 30 },
            Seg { start: 30, end: 40, pos: 31 },
        ];
        assert_eq!(
            compact(&segs),
            vec![Seg { start: 0, end: 20, pos: 15 }, Seg { start: 20, end: 40, pos: 31 }]
        );
    }
}
