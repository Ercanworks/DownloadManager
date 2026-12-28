//! Download queue: keeps every download in memory and in SQLite, starts queued
//! downloads up to the concurrency limit, reports progress and persists segment
//! positions so that a crash or power loss loses at most a few seconds of data.

use std::collections::{BTreeMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail};
use futures_util::FutureExt;
use reqwest::Client;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::db::Db;
use crate::download::{self, lock, Job, Outcome, Ready, Shared, Start};
use crate::filename;
use crate::media::{self, MediaJob, MediaProgress, MediaRequest};
use crate::relink;
use crate::types::{AddRequest, DownloadInfo, Event, Record, Seg, Settings, State};

/// Honest client name. Some servers and network filters drop requests that claim to be a
/// browser but do not behave like one; browser downloads get the real headers from the extension.
const USER_AGENT: &str = concat!("DownloadManager/", env!("CARGO_PKG_VERSION"));
/// How often the list is updated.
const TICK: Duration = Duration::from_millis(200);
/// The shown speed follows the average over this long...
const SPEED_WINDOW: Duration = Duration::from_secs(3);
/// ...gliding towards it with this time constant, so it moves in small steps (IDM-like).
const SPEED_GLIDE: f64 = 2.0;
/// A real change (limiter, lost connection, stall) moves the average this much (fraction
/// of the shown speed): then the shown speed follows quickly.
const SPEED_JUMP: f64 = 0.3;
const SPEED_CATCH_UP: f64 = 0.5;
/// Segment positions are written to disk every this many ticks (2 s).
const PERSIST_EVERY: u32 = 10;
/// ...as they were this long ago. Forcing the file data to disk (FlushFileBuffers) blocks
/// every write to the file for up to seconds on a fast download; Windows writes cached
/// data on its own within a few seconds, so positions this old are on disk without it.
/// A stop or the end of a download still flushes and saves the exact positions.
const PERSIST_LAG: Duration = Duration::from_secs(30);
/// A captured stream address older than this is found again before the download starts.
const REFRESH_AGE: i64 = 4 * 60;
/// How long the extension gets to find the address again; then the old one is used.
const REFRESH_WAIT: Duration = Duration::from_secs(150);
/// Fresh addresses per run of a download (a failure after a fresh one gets one more).
const MAX_REFRESHES: u32 = 2;
/// A stream address younger than this is not refreshed when it is refused.
const FRESH_FOR: i64 = 90;
/// Automatic new tries after a failure that may pass (connection lost, server busy).
const AUTO_RETRIES: u32 = 3;

type Emit = Box<dyn Fn(Event) + Send + Sync>;

pub struct Manager {
    inner: Arc<Inner>,
}

struct Inner {
    // Lock order: items, then db.
    items: Mutex<BTreeMap<i64, Item>>,
    db: Mutex<Db>,
    settings: Mutex<Settings>,
    client: Client,
    /// For video streams (playlists and segments): HTTP/2 when the server offers it, like
    /// the browser that played the stream. Segments are many small requests, which HTTP/2
    /// carries over one connection; some video servers refuse HTTP/1.1 clients.
    media_client: Client,
    timeout: Duration,
    /// Runtime captured in `new`, so methods may be called from any thread.
    rt: tokio::runtime::Handle,
    /// Must not call back into the manager.
    emit: Emit,
    closing: AtomicBool,
    limiter: Arc<crate::limit::Limiter>,
    /// Logs of failed video downloads.
    log_dir: PathBuf,
    /// Partial files of video downloads.
    parts_root: PathBuf,
    /// Connection limits learned per server (not kept across restarts).
    hosts: Arc<crate::hosts::HostLimits>,
}

struct Item {
    rec: Record,
    segs: Vec<Seg>,
    run: Option<Running>,
    /// Automatic new tries made since the user last started it.
    retries: u32,
    /// Fresh stream addresses received since the user last started it.
    refreshes: u32,
    /// Waiting for a fresh stream address (counts as running for the queue).
    refreshing: bool,
    /// The server's rate limit of this run was reported.
    limit_reported: bool,
    /// Waits for its new address from the browser (IDM's "Refresh download address").
    awaiting: bool,
    /// Its page was looked at for a new address since the user last started it.
    relinked: bool,
    /// Action when it finishes ("Options on completion"; not kept across restarts).
    on_done: String,
}

impl Item {
    fn new(rec: Record, segs: Vec<Seg>) -> Item {
        Item { rec, segs, run: None, retries: 0, refreshes: 0, refreshing: false, limit_reported: false, awaiting: false, relinked: false, on_done: String::new() }
    }
}

/// The server a download comes from, for the per-server queue limit: the registrable domain,
/// so cdn1.example.com and cdn2.example.com count as one, but nowtv.com.tr and trt.com.tr do not.
fn server_of(url: &str) -> String {
    let host = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)).unwrap_or_default();
    if host.parse::<std::net::IpAddr>().is_ok() {
        return host;
    }
    psl::domain_str(&host).unwrap_or(&host).to_string()
}

/// Failures that a fresh stream address may cure (expired or one-time links).
fn link_problem(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    ["no longer works", "http 401", "http 403", "http 404", "http 410", "forbidden", "expired", "error sending request", "not found", "unable to download"]
        .iter()
        .any(|k| m.contains(k))
}

/// Failures worth trying again by themselves a little later.
fn transient(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    !["cannot ", "disk", "web page instead", "http 404", "http 410", "drm", "was not found", "unsupported url", "no video", "only http", "invalid url", "internal error"]
        .iter()
        .any(|k| m.contains(k))
}

struct Running {
    cancel: CancellationToken,
    /// State to enter when the run ends because it was cancelled.
    stop_as: State,
    shared: Option<Arc<Shared>>,
    /// Progress of a yt-dlp download.
    media: Option<Arc<MediaProgress>>,
    task: Option<JoinHandle<()>>,
    /// Segment positions taken every `PERSIST_EVERY` ticks, until `PERSIST_LAG` old.
    snapshots: VecDeque<(Instant, Vec<Seg>)>,
    /// Recent (time, bytes downloaded) readings, at most `SPEED_WINDOW` old.
    samples: VecDeque<(Instant, u64)>,
    speed: f64,
    /// This download's limiter, chained to the global one.
    limiter: Arc<crate::limit::Limiter>,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn info(item: &Item) -> DownloadInfo {
    let r = &item.rec;
    let mut total = r.total;
    let mut file_name = r.file_name.clone();
    let mut active = Vec::new();
    let mut lanes = Vec::new();
    let mut joining = false;
    let (downloaded, segments, connections, speed) = match &item.run {
        Some(Running { shared: Some(s), speed, .. }) => {
            active = s.active_flags();
            (s.downloaded(), s.segments(), s.connections(), *speed as u64)
        }
        Some(Running { media: Some(m), speed, .. }) => {
            let t = m.total.load(Ordering::Relaxed);
            total = (t > 0).then_some(t);
            if let Some(title) = lock(&m.title).clone() {
                file_name = title;
            }
            active = lock(&m.active).clone();
            lanes = lock(&m.lanes).clone();
            joining = m.joining.load(Ordering::Relaxed);
            let downloaded = m.downloaded.load(Ordering::Relaxed);
            // yt-dlp does not report its connections: one while data comes in.
            let connections = m.connections.load(Ordering::Relaxed).max(usize::from(downloaded > 0));
            (downloaded, lock(&m.segments).clone(), connections, *speed as u64)
        }
        _ => (item.segs.iter().map(Seg::done).sum(), item.segs.clone(), 0, 0),
    };
    let downloaded = if r.state == State::Completed { r.total.unwrap_or(downloaded) } else { downloaded };
    DownloadInfo {
        id: r.id,
        url: r.url.clone(),
        file_name,
        dir: r.dir.clone(),
        total,
        video: r.media.is_some(),
        later: r.later,
        queue: r.queue,
        speed_limit_kb: r.speed_limit_kb,
        page: r
            .media
            .as_ref()
            .map(|m| if m.page_url.is_empty() { m.referer.clone() } else { m.page_url.clone() })
            .or_else(|| r.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("referer")).map(|(_, v)| v.clone()))
            .unwrap_or_default(),
        on_done: item.on_done.clone(),
        awaiting: item.awaiting,
        downloaded,
        state: r.state,
        error: r.error.clone(),
        resumable: r.resumable,
        speed,
        connections,
        segments,
        active,
        lanes,
        joining,
        created_at: r.created_at,
        completed_at: r.completed_at,
    }
}

impl Manager {
    /// Opens the database and starts the queue. Must be called inside a Tokio runtime.
    pub fn new(db_path: &Path, emit: impl Fn(Event) + Send + Sync + 'static) -> anyhow::Result<Manager> {
        Self::with_timeout(db_path, download::READ_TIMEOUT, emit)
    }

    /// Like `new`, with a custom limit for how long a silent server is waited for.
    pub fn with_timeout(
        db_path: &Path,
        timeout: Duration,
        emit: impl Fn(Event) + Send + Sync + 'static,
    ) -> anyhow::Result<Manager> {
        let db = Db::open(db_path)?;
        let settings: Settings =
            db.get_setting("settings")?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let mut items = BTreeMap::new();
        for (mut rec, segs) in db.load_all()? {
            // Interrupted by a crash or shutdown: continue automatically.
            if rec.state == State::Downloading {
                rec.state = State::Queued;
                db.update(&rec)?;
            }
            items.insert(rec.id, Item::new(rec, segs));
        }
        let client = Client::builder()
            .user_agent(USER_AGENT)
            // Separate TCP connections; HTTP/2 would multiplex them into one.
            .http1_only()
            .connect_timeout(Duration::from_secs(20))
            .pool_idle_timeout(Duration::from_secs(30))
            .build()?;
        let media_client = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(20))
            .pool_idle_timeout(Duration::from_secs(30))
            .build()?;
        let inner = Arc::new(Inner {
            items: Mutex::new(items),
            db: Mutex::new(db),
            settings: Mutex::new(settings),
            client,
            media_client,
            timeout,
            rt: tokio::runtime::Handle::current(),
            emit: Box::new(emit),
            closing: AtomicBool::new(false),
            limiter: Default::default(),
            hosts: Default::default(),
            parts_root: media::parts_root(db_path),
            log_dir: db_path.parent().map(|p| p.join("logs")).unwrap_or_else(|| PathBuf::from("logs")),
        });
        inner.apply_speed_limit();
        if lock(&inner.settings).proxy_rotation {
            inner.load_proxies();
        }
        inner.rt.spawn(ticker(Arc::downgrade(&inner)));
        inner.schedule();
        Ok(Manager { inner })
    }

    pub fn list(&self) -> Vec<DownloadInfo> {
        let items = lock(&self.inner.items);
        let mut list: Vec<&Item> = items.values().collect();
        list.sort_by_key(|i| i.rec.position);
        list.into_iter().map(info).collect()
    }

    pub fn add(&self, req: AddRequest) -> anyhow::Result<i64> {
        let url = reqwest::Url::parse(req.url.trim()).map_err(|_| anyhow!("Invalid URL: {}", req.url.trim()))?;
        if !matches!(url.scheme(), "http" | "https") {
            bail!("Only HTTP and HTTPS addresses are supported");
        }
        let given = req.file_name.as_deref().map(filename::sanitize).filter(|n| !n.is_empty());
        let checksum = crate::checksum::parse(req.checksum.as_deref().unwrap_or("")).map_err(|e| anyhow!(e))?;
        let rec = Record {
            id: 0,
            url: url.to_string(),
            file_name: given.clone().unwrap_or_else(|| filename::from_url(url.as_str())),
            name_fixed: given.is_some(),
            dir: match req.dir.filter(|d| !d.trim().is_empty()) {
                Some(d) => d,
                None => {
                    let referer = req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("referer")).map(|(_, v)| v.as_str()).unwrap_or("");
                    self.folder_for_site(&given.clone().unwrap_or_else(|| filename::from_url(url.as_str())), &[referer, url.as_str()])
                }
            },
            total: None,
            state: if req.start { State::Queued } else { State::Paused },
            error: None,
            resumable: false,
            started: false,
            validator: None,
            headers: req.headers,
            media: None,
            later: !req.start || req.queue,
            queue: 0,
            speed_limit_kb: 0,
            checksum,
            created_at: now(),
            completed_at: None,
            position: 0,
        };
        self.insert(rec)
    }

    /// Adds a video/audio download sent by the browser extension. Plain files go to the
    /// HTTP engine with the browser's headers; everything else to yt-dlp.
    pub fn add_media(&self, req: MediaRequest) -> anyhow::Result<i64> {
        self.add_media_with(req, false)
    }

    /// Like `add_media`, into the main download queue (series downloads).
    pub fn add_media_queued(&self, req: MediaRequest) -> anyhow::Result<i64> {
        self.add_media_with(req, true)
    }

    fn add_media_with(&self, req: MediaRequest, queue: bool) -> anyhow::Result<i64> {
        let url = reqwest::Url::parse(req.url.trim()).map_err(|_| anyhow!("Invalid URL: {}", req.url.trim()))?;
        if !matches!(url.scheme(), "http" | "https") {
            bail!("Only HTTP and HTTPS addresses are supported");
        }
        let mut req = req;
        if req.refresh.is_some() && req.resolved_at == 0 {
            req.resolved_at = now();
        }
        if req.is_plain_file() {
            let ext = std::path::Path::new(&filename::from_url(url.as_str()))
                .extension()
                .map(|e| e.to_string_lossy().into_owned());
            let file_name = req.file_name.clone().filter(|n| !n.trim().is_empty()).or_else(|| {
                (!req.title.trim().is_empty()).then(|| match &ext {
                    Some(ext) => format!("{}.{ext}", req.title.trim()),
                    None => req.title.trim().to_string(),
                })
            });
            let dir = req.dir.clone();
            return self.add(AddRequest { url: url.to_string(), file_name, dir, headers: req.http_headers(), start: true, queue, checksum: None });
        }
        let ext = if req.audio { "mp3" } else { "mp4" };
        let file_name = match req.file_name.clone().filter(|n| !n.trim().is_empty()) {
            Some(n) => {
                // The own HLS downloader names the file after the title.
                req.title = std::path::Path::new(&n).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or(n.clone());
                filename::sanitize(&n)
            }
            None => {
                let base = if req.title.trim().is_empty() { filename::from_url(url.as_str()) } else { req.title.trim().to_string() };
                format!("{}.{ext}", filename::sanitize(&base))
            }
        };
        let dir = req
            .dir
            .clone()
            .filter(|d| !d.trim().is_empty())
            .unwrap_or_else(|| self.folder_for_site(&file_name, &[&req.page_url, &req.referer, url.as_str()]));
        let rec = Record {
            id: 0,
            url: url.to_string(),
            file_name,
            name_fixed: false,
            dir,
            total: None,
            state: State::Queued,
            error: None,
            resumable: true,
            started: false,
            validator: None,
            headers: Vec::new(),
            media: Some(req),
            later: queue,
            queue: 0,
            speed_limit_kb: 0,
            checksum: None,
            created_at: now(),
            completed_at: None,
            position: 0,
        };
        self.insert(rec)
    }

    /// Default folder for a file: the download folder, or its IDM category subfolder.
    /// Like `folder_for`, but a site folder wins when one of `urls` (page, referer, file)
    /// belongs to a site the user gave a folder.
    pub fn folder_for_site(&self, file_name: &str, urls: &[&str]) -> String {
        let s = self.settings();
        for u in urls {
            let Some(host) = reqwest::Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_string)) else { continue };
            if let Some(f) = s.site_folders.iter().find(|f| !f.dir.trim().is_empty() && crate::types::site_excepted(std::slice::from_ref(&f.site), &host)) {
                return f.dir.clone();
            }
        }
        self.folder_for(file_name)
    }

    pub fn folder_for(&self, file_name: &str) -> String {
        let s = self.settings();
        let sub = filename::category_folder(file_name);
        if !s.category_folders || sub.is_empty() {
            return s.download_dir;
        }
        PathBuf::from(&s.download_dir).join(sub).to_string_lossy().into_owned()
    }

    /// Size and name of a link before downloading (for the "Download File Info" dialog).
    /// The last value is true when the server answers with a web page.
    pub async fn inspect(&self, url: &str, headers: &[(String, String)]) -> (Option<u64>, Option<String>, bool) {
        let send = |with_ua: bool| {
            let mut rb = self.inner.client.get(url).header(reqwest::header::RANGE, "bytes=0-0").timeout(Duration::from_secs(15));
            for (k, v) in headers {
                if with_ua || !download::is_browser_header(k) {
                    rb = rb.header(k.as_str(), v.as_str());
                }
            }
            rb.send()
        };
        // Without the browser's User-Agent if the server cuts the connection (see download.rs).
        let resp = match send(true).await {
            Ok(r) => Ok(r),
            Err(_) => send(false).await,
        };
        let Ok(resp) = resp else { return (None, None, false) };
        if !resp.status().is_success() {
            return (None, None, false);
        }
        let page = download::is_web_page(&resp);
        let size = if resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            resp.headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit('/').next())
                .and_then(|t| t.trim().parse().ok())
        } else {
            resp.content_length()
        };
        (size, Some(filename::from_response(&resp)), page)
    }

    /// Real qualities of a link (for the extension's panel).
    pub async fn probe(&self, req: MediaRequest) -> serde_json::Value {
        let started = std::time::Instant::now();
        let v = media::probe(&self.inner.media_client, &req).await;
        // One line per analysis: which way it went and how long it took (logs\probe.log).
        let host = reqwest::Url::parse(&req.url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let line = format!(
            "{secs} {} ms={} kind={} stream={} via={} host={host}{}
",
            if v.get("error").is_some() { "ERR" } else { "OK" },
            started.elapsed().as_millis(), req.kind, req.stream, v["via"].as_str().unwrap_or("-"),
            v["error"].as_str().map(|e| format!(" error={e}")).unwrap_or_default(),
        );
        let _ = std::fs::create_dir_all(&self.inner.log_dir);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.inner.log_dir.join("probe.log")) {
            let _ = std::io::Write::write_all(&mut f, line.as_bytes());
        }
        v
    }

    fn insert(&self, mut rec: Record) -> anyhow::Result<i64> {
        {
            let mut items = lock(&self.inner.items);
            let db = lock(&self.inner.db);
            rec.position = db.max_position()? + 1;
            rec.id = db.insert(&rec)?;
            drop(db);
            let item = Item::new(rec.clone(), Vec::new());
            (self.inner.emit)(Event::Updated(vec![info(&item)]));
            items.insert(rec.id, item);
        }
        self.inner.schedule();
        Ok(rec.id)
    }

    pub fn pause(&self, id: i64) {
        let mut items = lock(&self.inner.items);
        let Some(item) = items.get_mut(&id) else { return };
        if let Some(run) = item.run.as_mut() {
            run.stop_as = State::Paused;
            run.cancel.cancel();
        } else if item.rec.state == State::Queued {
            item.rec.state = State::Paused;
            self.inner.save_and_emit(item);
        }
    }

    pub fn resume(&self, id: i64) {
        {
            let mut items = lock(&self.inner.items);
            let Some(item) = items.get_mut(&id) else { return };
            if let Some(run) = item.run.as_mut() {
                // Still stopping after a pause: queue it again once it has stopped.
                if run.cancel.is_cancelled() {
                    run.stop_as = State::Queued;
                }
                return;
            }
            if !matches!(item.rec.state, State::Paused | State::Error) {
                return;
            }
            item.retries = 0;
            item.refreshes = 0;
            item.relinked = false;
            item.rec.state = State::Queued;
            item.rec.error = None;
            self.inner.save_and_emit(item);
        }
        self.inner.schedule();
    }

    /// Discards downloaded data and starts again from the beginning.
    pub fn restart(&self, id: i64) {
        {
            let mut items = lock(&self.inner.items);
            let Some(item) = items.get_mut(&id) else { return };
            if item.run.is_some() {
                return;
            }
            item.retries = 0;
            item.refreshes = 0;
            item.relinked = false;
            let r = &mut item.rec;
            r.state = State::Queued;
            r.error = None;
            r.total = None;
            r.resumable = false;
            r.validator = None;
            r.completed_at = None;
            item.segs.clear();
            if r.media.is_some() {
                let _ = std::fs::remove_dir_all(media::parts_dir(&self.inner.parts_root, id, item.rec.created_at));
            }
            let _ = lock(&self.inner.db).save_segments(id, &[]);
            self.inner.save_and_emit(item);
        }
        self.inner.schedule();
    }

    /// Removes a download from the list. The partial file is always deleted; a finished
    /// file is moved to the Recycle Bin only when `delete_file` is set.
    pub async fn remove(&self, id: i64, delete_file: bool) {
        let task = {
            let mut items = lock(&self.inner.items);
            let Some(item) = items.get_mut(&id) else { return };
            item.run.as_mut().and_then(|run| {
                run.stop_as = State::Paused;
                run.cancel.cancel();
                run.task.take()
            })
        };
        if let Some(task) = task {
            let _ = task.await;
        }
        let item = {
            let mut items = lock(&self.inner.items);
            let item = items.remove(&id);
            if item.is_some() {
                let _ = lock(&self.inner.db).delete(id);
            }
            item
        };
        let Some(item) = item else { return };
        if item.rec.media.is_some() {
            let _ = std::fs::remove_dir_all(media::parts_dir(&self.inner.parts_root, id, item.rec.created_at));
        }
        let dir = Path::new(&item.rec.dir);
        if item.rec.state != State::Completed && item.rec.started {
            let _ = std::fs::remove_file(filename::part_path(dir, &item.rec.file_name));
        }
        if delete_file && item.rec.state == State::Completed {
            let _ = trash::delete(dir.join(&item.rec.file_name));
        }
        (self.inner.emit)(Event::Removed(id));
    }

    /// A fresh stream address found by the extension for a download that asked for one.
    /// The rest (name, folder, chosen quality) stays as it was. False if it no longer waits.
    pub fn refresh_media(&self, id: i64, fresh: MediaRequest) -> bool {
        {
            let mut items = lock(&self.inner.items);
            let Some(item) = items.get_mut(&id) else { return false };
            if item.run.is_some() || item.rec.media.is_none() {
                return false;
            }
            let old = item.rec.media.as_mut().expect("checked");
            old.url = fresh.url.clone();
            old.stream = fresh.stream;
            old.manifest = fresh.manifest;
            old.manifest_url = fresh.manifest_url;
            old.cookies = fresh.cookies;
            old.impersonate = fresh.impersonate;
            if !fresh.referer.is_empty() {
                old.referer = fresh.referer;
            }
            if !fresh.user_agent.is_empty() {
                old.user_agent = fresh.user_agent;
            }
            // Format ids of a page analysis may change; resolutions do not.
            if fresh.selector.is_some() || old.selector.is_some() {
                old.selector = fresh.selector;
            }
            old.resolved_at = now();
            item.rec.url = fresh.url;
            item.refreshing = false;
            item.refreshes += 1;
            if matches!(item.rec.state, State::Queued | State::Error) {
                item.rec.state = State::Queued;
                item.rec.error = None;
            }
            self.inner.save_and_emit(item);
        }
        self.inner.schedule();
        true
    }

    /// The extension could not find the stream again: go on with the address it has.
    pub fn refresh_failed(&self, id: i64) {
        {
            let mut items = lock(&self.inner.items);
            let Some(item) = items.get_mut(&id) else { return };
            if !item.refreshing {
                return;
            }
            item.refreshing = false;
            item.refreshes = MAX_REFRESHES;
        }
        self.inner.schedule();
    }

    /// IDM's "Refresh download address": asks the extension for a fresh stream address.
    pub fn request_refresh(&self, id: i64) -> bool {
        let mut items = lock(&self.inner.items);
        let Some(item) = items.get_mut(&id) else { return false };
        if item.run.is_some() || item.refreshing || item.rec.state == State::Completed {
            return false;
        }
        let Some(info) = item.rec.media.as_ref().and_then(|m| m.refresh.clone()) else { return false };
        item.refreshes = 0;
        self.inner.ask_refresh(item, info);
        true
    }

    /// IDM's "Refresh download address" for a plain file: the next download of the same file
    /// taken over from the browser becomes this download's address (the data so far is kept).
    /// Returns the page the file came from, to open in the browser ("" if unknown).
    pub fn await_address(&self, id: i64) -> Option<String> {
        let mut items = lock(&self.inner.items);
        let ok = items.get(&id).is_some_and(|i| i.rec.media.is_none() && i.run.is_none() && i.rec.state != State::Completed);
        if !ok {
            return None;
        }
        for item in items.values_mut().filter(|i| i.awaiting) {
            item.awaiting = false;
            (self.inner.emit)(Event::Updated(vec![info(item)]));
        }
        let item = items.get_mut(&id).expect("checked");
        if item.rec.state == State::Queued {
            item.rec.state = State::Paused;
        }
        item.awaiting = true;
        self.inner.save_and_emit(item);
        Some(item.rec.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("referer")).map(|(_, v)| v.clone()).unwrap_or_default())
    }

    /// A download taken over from the browser: if it is the file a download waits a new
    /// address for (same size or same name), that download continues from it. Returns its id.
    pub fn take_address(&self, url: &str, headers: &[(String, String)], file_name: &str, size: Option<u64>) -> Option<i64> {
        let id = {
            let mut items = lock(&self.inner.items);
            let item = items.values_mut().find(|i| i.awaiting)?;
            let same_size = size.zip(item.rec.total).is_some_and(|(a, b)| a == b);
            if !same_size && filename::base_name(file_name) != filename::base_name(&item.rec.file_name) {
                return None;
            }
            item.awaiting = false;
            item.retries = 0;
            item.relinked = false;
            item.rec.url = url.to_string();
            item.rec.headers = headers.to_vec();
            item.rec.state = State::Queued;
            item.rec.error = None;
            self.inner.save_and_emit(item);
            item.rec.id
        };
        self.inner.schedule();
        Some(id)
    }

    /// Addresses and headers for an export; videos by the page they were found on.
    pub fn export(&self, ids: &[i64]) -> Vec<crate::links::Link> {
        let items = lock(&self.inner.items);
        let mut list: Vec<&Item> = ids.iter().filter_map(|id| items.get(id)).collect();
        list.sort_by_key(|i| i.rec.position);
        list.into_iter()
            .map(|i| match &i.rec.media {
                Some(m) if !m.page_url.is_empty() => {
                    let referer = (!m.referer.is_empty()).then(|| ("Referer".to_string(), m.referer.clone()));
                    (m.page_url.clone(), referer.into_iter().collect())
                }
                _ => (i.rec.url.clone(), i.rec.headers.clone()),
            })
            .collect()
    }

    /// IDM's per-download "Speed Limiter" (KB/s, 0 = none; applies at once to a running
    /// download) and "Options on completion".
    pub fn set_download_options(&self, id: i64, speed_limit_kb: u64, on_done: &str) {
        let mut items = lock(&self.inner.items);
        let Some(item) = items.get_mut(&id) else { return };
        item.rec.speed_limit_kb = speed_limit_kb;
        item.on_done = on_done.to_string();
        if let Some(run) = &item.run {
            run.limiter.set(speed_limit_kb * 1024);
        }
        self.inner.save_and_emit(item);
    }

    /// The latest download of the same address or, for videos, of the same page (IDM's
    /// duplicate check in "Download File Info").
    pub fn find_duplicate(&self, url: &str, page_url: &str) -> Option<DownloadInfo> {
        let url = reqwest::Url::parse(url.trim()).map(|u| u.to_string()).unwrap_or_else(|_| url.trim().to_string());
        let items = lock(&self.inner.items);
        items
            .values()
            .filter(|i| {
                i.rec.url == url || (!page_url.is_empty() && i.rec.media.as_ref().is_some_and(|m| m.page_url == page_url))
            })
            .max_by_key(|i| (i.rec.created_at, i.rec.id))
            .map(info)
    }

    /// Downloads waiting for a fresh stream address.
    pub fn refresh_pending(&self) -> Vec<(i64, serde_json::Value)> {
        let items = lock(&self.inner.items);
        items
            .values()
            .filter(|i| i.refreshing)
            .filter_map(|i| Some((i.rec.id, i.rec.media.as_ref()?.refresh.clone()?)))
            .collect()
    }

    /// Folder and file of a download (the file exists only when completed).
    pub fn location(&self, id: i64) -> Option<(PathBuf, PathBuf, bool)> {
        let items = lock(&self.inner.items);
        let r = &items.get(&id)?.rec;
        let dir = PathBuf::from(&r.dir);
        let file = dir.join(&r.file_name);
        Some((dir, file, r.state == State::Completed))
    }

    pub fn settings(&self) -> Settings {
        lock(&self.inner.settings).clone()
    }

    pub fn set_settings(&self, mut s: Settings) -> anyhow::Result<()> {
        s.max_concurrent = s.max_concurrent.clamp(1, 20);
        s.connections = s.connections.clamp(1, 32);
        s.queue_concurrent = s.queue_concurrent.clamp(1, 20);
        for q in &mut s.queues {
            q.concurrent = q.concurrent.clamp(1, 20);
        }
        if s.download_dir.trim().is_empty() {
            bail!("Download folder is required");
        }
        lock(&self.inner.db).set_setting("settings", &serde_json::to_string(&s)?)?;
        let proxies_changed = {
            let old = lock(&self.inner.settings);
            (old.proxy_rotation, &old.proxy_list, &old.proxy_source) != (s.proxy_rotation, &s.proxy_list, &s.proxy_source)
        };
        // Downloads of a deleted queue go to the main queue.
        {
            let mut items = lock(&self.inner.items);
            for item in items.values_mut().filter(|i| i.rec.queue != 0 && !s.queues.iter().any(|q| q.id == i.rec.queue)) {
                item.rec.queue = 0;
                self.inner.save_and_emit(item);
            }
        }
        *lock(&self.inner.settings) = s;
        self.inner.apply_speed_limit();
        if proxies_changed {
            self.inner.load_proxies();
        }
        self.inner.schedule();
        Ok(())
    }

    /// Puts downloads into the main queue or takes them out of it.
    pub fn set_later(&self, ids: &[i64], later: bool) {
        self.set_queue(ids, later.then_some(0));
    }

    /// Moves downloads into queue `q` (0 = main queue), or out of every queue (None).
    pub fn set_queue(&self, ids: &[i64], q: Option<i64>) {
        let mut items = lock(&self.inner.items);
        for id in ids {
            if let Some(item) = items.get_mut(id) {
                let (later, queue) = (q.is_some(), q.unwrap_or(0));
                if (item.rec.later, item.rec.queue) != (later, queue) {
                    item.rec.later = later;
                    item.rec.queue = queue;
                    self.inner.save_and_emit(item);
                }
            }
        }
        drop(items);
        self.inner.schedule();
    }

    /// IDM's "Start Queue": every unfinished download of queue `q`.
    /// Returns how many downloads were started.
    pub fn start_queue(&self, q: i64) -> usize {
        let ids = self.queue(q, |s| matches!(s, State::Paused | State::Error));
        for &id in &ids {
            self.resume(id);
        }
        ids.len()
    }

    /// IDM's "Stop Queue": stops the queue's downloads; they stay in the queue.
    pub fn stop_queue(&self, q: i64) {
        for id in self.queue(q, |s| matches!(s, State::Downloading | State::Queued)) {
            self.pause(id);
        }
    }

    /// True while queue `q` has downloads that are not finished.
    pub fn queue_busy(&self, q: i64) -> bool {
        !self.queue(q, |s| matches!(s, State::Downloading | State::Queued)).is_empty()
    }

    /// True while any queue has downloads that are not finished.
    pub fn any_queue_busy(&self) -> bool {
        let items = lock(&self.inner.items);
        items.values().any(|i| i.rec.later && matches!(i.rec.state, State::Downloading | State::Queued))
    }

    fn queue(&self, q: i64, which: impl Fn(State) -> bool) -> Vec<i64> {
        let items = lock(&self.inner.items);
        items.values().filter(|i| i.rec.later && i.rec.queue == q && which(i.rec.state)).map(|i| i.rec.id).collect()
    }

    /// Stops all downloads, keeping them queued for the next start.
    pub async fn shutdown(&self) {
        self.inner.closing.store(true, Ordering::SeqCst);
        let tasks: Vec<JoinHandle<()>> = {
            let mut items = lock(&self.inner.items);
            items
                .values_mut()
                .filter_map(|i| i.run.as_mut())
                .filter_map(|run| {
                    run.stop_as = State::Queued;
                    run.cancel.cancel();
                    run.task.take()
                })
                .collect()
        };
        for task in tasks {
            let _ = task.await;
        }
    }
}

impl Inner {
    fn apply_speed_limit(&self) {
        let s = lock(&self.settings).clone();
        self.limiter.set(if s.speed_limit_on { s.speed_limit_kb.max(1) * 1024 } else { 0 });
    }

    /// (Re)loads the proxy pool of IP rotation; an empty pool turns rotation off.
    fn load_proxies(&self) {
        let s = lock(&self.settings).clone();
        if !s.proxy_rotation {
            crate::rotator::set_pool("");
            return;
        }
        let client = self.client.clone();
        self.rt.spawn(async move {
            crate::rotator::load(&s.proxy_list, &s.proxy_source, &client).await;
        });
    }

    fn save_and_emit(&self, item: &Item) {
        let _ = lock(&self.db).update(&item.rec);
        (self.emit)(Event::Updated(vec![info(item)]));
    }

    fn schedule(self: &Arc<Self>) {
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        let (max, connections, settings) = {
            let s = lock(&self.settings);
            (s.max_concurrent.max(1), s.connections.max(1), s.clone())
        };
        let mut items = lock(&self.items);
        let busy = |i: &Item| i.run.is_some() || i.refreshing;
        let mut running = items.values().filter(|i| busy(i)).count();
        // Every queue has its own limit, per server: a season from one site downloads one
        // episode at a time, episodes from different servers download side by side.
        let mut running_in_queue: std::collections::HashMap<(i64, String), usize> = std::collections::HashMap::new();
        for i in items.values().filter(|i| busy(i) && i.rec.later) {
            *running_in_queue.entry((i.rec.queue, server_of(&i.rec.url))).or_default() += 1;
        }
        if running >= max {
            return;
        }
        let mut queued: Vec<(i64, i64)> = items
            .values()
            .filter(|i| i.rec.state == State::Queued && i.run.is_none() && !i.refreshing)
            .map(|i| (i.rec.position, i.rec.id))
            .collect();
        queued.sort_unstable();
        for (_, id) in queued {
            if running >= max {
                break;
            }
            let in_queue = items.get(&id).is_some_and(|i| i.rec.later);
            let server = items.get(&id).map(|i| (i.rec.queue, server_of(&i.rec.url))).unwrap_or_default();
            if in_queue && running_in_queue.get(&server).copied().unwrap_or(0) >= settings.queue_limit(server.0) {
                continue;
            }
            // A stream address captured long ago has probably expired: get a fresh one first.
            if let Some(item) = items.get_mut(&id) {
                let stale = item.rec.media.as_ref().filter(|m| m.refresh.is_some() && now() - m.resolved_at > REFRESH_AGE);
                if let (Some(m), 0) = (stale, item.refreshes) {
                    let info = m.refresh.clone().unwrap_or_default();
                    self.ask_refresh(item, info);
                    running += 1;
                    if in_queue {
                        *running_in_queue.entry(server.clone()).or_default() += 1;
                    }
                    continue;
                }
            }
            self.start(&mut items, id, connections);
            running += 1;
            if in_queue {
                *running_in_queue.entry(server).or_default() += 1;
            }
        }
    }

    /// Marks the download as waiting for a fresh address and tells the app. If none comes
    /// in time, it goes on with the address it has.
    fn ask_refresh(self: &Arc<Self>, item: &mut Item, info: serde_json::Value) {
        item.refreshing = true;
        let id = item.rec.id;
        (self.emit)(Event::Refresh { id, info });
        let inner = Arc::downgrade(self);
        self.rt.spawn(async move {
            tokio::time::sleep(REFRESH_WAIT).await;
            let Some(inner) = inner.upgrade() else { return };
            let timed_out = {
                let mut items = lock(&inner.items);
                match items.get_mut(&id) {
                    Some(item) if item.refreshing => {
                        item.refreshing = false;
                        item.refreshes = MAX_REFRESHES;
                        true
                    }
                    _ => false,
                }
            };
            if timed_out {
                inner.schedule();
            }
        });
    }

    /// Looks for the download's new address on `page`; continues from it if it is the same file.
    fn relink(self: &Arc<Self>, item: &Item, page: String, message: String) {
        let id = item.rec.id;
        let (url, headers, file_name) = (item.rec.url.clone(), item.rec.headers.clone(), item.rec.file_name.clone());
        let total = item.rec.total.filter(|_| item.rec.started);
        let client = self.client.clone();
        let inner = Arc::downgrade(self);
        self.rt.spawn(async move {
            let lost = relink::Lost { url: &url, headers: &headers, file_name: &file_name, total };
            let found = relink::find(&client, &page, &lost).await;
            let Some(inner) = inner.upgrade() else { return };
            {
                let mut items = lock(&inner.items);
                let Some(item) = items.get_mut(&id) else { return };
                item.refreshing = false;
                // Touched meanwhile (started, removed from the error state, given an address).
                if item.run.is_some() || item.rec.state != State::Error || item.rec.url != url {
                    inner.save_and_emit(item);
                    drop(items);
                    inner.schedule();
                    return;
                }
                match found {
                    Some(new) => {
                        item.rec.headers = relink::headers_for(&new, &url, &headers);
                        item.rec.url = new;
                        item.rec.state = State::Queued;
                        item.rec.error = None;
                    }
                    None => item.rec.error = Some(format!("{message} (no new address found on the page: use Refresh download address)")),
                }
                inner.save_and_emit(item);
            }
            inner.schedule();
        });
    }

    /// An automatic new try of a failed download (if nobody touched it meanwhile).
    fn retry_later(self: &Arc<Self>, id: i64, attempt: u32, wait: Duration) {
        let inner = Arc::downgrade(self);
        self.rt.spawn(async move {
            tokio::time::sleep(wait).await;
            let Some(inner) = inner.upgrade() else { return };
            {
                let mut items = lock(&inner.items);
                let Some(item) = items.get_mut(&id) else { return };
                if item.rec.state != State::Error || item.run.is_some() || item.retries != attempt {
                    return;
                }
                item.rec.state = State::Queued;
                item.rec.error = None;
                inner.save_and_emit(item);
            }
            inner.schedule();
        });
    }

    fn start(self: &Arc<Self>, items: &mut BTreeMap<i64, Item>, id: i64, connections: usize) {
        let Some(item) = items.get_mut(&id) else { return };
        item.rec.state = State::Downloading;
        item.rec.error = None;
        item.limit_reported = false;
        item.awaiting = false;
        let cancel = CancellationToken::new();
        let limiter = Arc::new(crate::limit::Limiter::chained(self.limiter.clone(), item.rec.speed_limit_kb * 1024));
        if let Some(req) = item.rec.media.clone() {
            // Only an address captured a while ago can have expired; a fresh one that is refused
            // is a server rule (e.g. bot protection) that yt-dlp may pass.
            let req_refreshable = req.refresh.is_some() && item.refreshes < MAX_REFRESHES && now() - req.resolved_at > FRESH_FOR;
            let progress = Arc::new(MediaProgress::default());
            let rotate = lock(&self.settings).proxy_rotation && crate::rotator::status().0 > 0;
            let job = MediaJob { rotate, file_name: item.rec.file_name.clone(), limiter: limiter.clone(), client: self.media_client.clone(), connections, timeout: self.timeout, id, created_at: item.rec.created_at, dir: PathBuf::from(&item.rec.dir), req, cancel: cancel.clone(), log_dir: self.log_dir.clone(), parts_root: self.parts_root.clone(), refreshable: req_refreshable };
            let inner = self.clone();
            let p = progress.clone();
            let task = self.rt.spawn(async move {
                let outcome = AssertUnwindSafe(media::run(job, p))
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| Outcome::Failed("Internal error".into()));
                inner.finish(id, outcome);
            });
            item.run = Some(Running {
                cancel,
                stop_as: State::Paused,
                shared: None,
                media: Some(progress),
                task: Some(task),
                snapshots: VecDeque::new(),
                samples: VecDeque::new(),
                speed: 0.0,
                limiter,
            });
            self.save_and_emit(item);
            return;
        }
        let job = Arc::new(Job {
            client: self.client.clone(),
            url: item.rec.url.clone(),
            headers: item.rec.headers.clone(),
            validator: item.rec.validator.clone(),
            checksum: item.rec.checksum.clone(),
            connections,
            cancel: cancel.clone(),
            timeout: self.timeout,
            drop_user_agent: Default::default(),
            limiter: limiter.clone(),
            hosts: self.hosts.clone(),
        });
        let start = Start {
            dir: PathBuf::from(&item.rec.dir),
            file_name: item.rec.file_name.clone(),
            name_fixed: item.rec.name_fixed,
            started: item.rec.started,
            resumable: item.rec.resumable,
            total: item.rec.total,
            segs: item.segs.clone(),
        };
        let inner = self.clone();
        // The task cannot reach on_ready/finish before this function returns: both
        // need the items lock, which the caller holds.
        let task = self.rt.spawn(async move {
            let ready_inner = inner.clone();
            let run = download::run(job, start, move |ready, shared| ready_inner.on_ready(id, ready, shared));
            let outcome = AssertUnwindSafe(run)
                .catch_unwind()
                .await
                .unwrap_or_else(|_| Outcome::Failed("Internal error".into()));
            inner.finish(id, outcome);
        });
        item.run = Some(Running {
            cancel,
            stop_as: State::Paused,
            shared: None,
            media: None,
            task: Some(task),
            snapshots: VecDeque::new(),
            samples: VecDeque::new(),
            speed: 0.0,
            limiter,
        });
        self.save_and_emit(item);
    }

    fn on_ready(&self, id: i64, ready: Ready, shared: Arc<Shared>) {
        let mut items = lock(&self.items);
        let Some(item) = items.get_mut(&id) else { return };
        let r = &mut item.rec;
        r.file_name = ready.file_name;
        r.total = ready.total;
        r.resumable = ready.resumable;
        r.validator = ready.validator;
        if r.checksum.is_none() {
            r.checksum = ready.checksum;
        }
        r.started = true;
        r.name_fixed = true;
        if let Some(run) = item.run.as_mut() {
            run.samples.clear(); // the bytes already on disk are not speed
            run.shared = Some(shared);
        }
        self.save_and_emit(item);
    }

    fn finish(self: &Arc<Self>, id: i64, outcome: Outcome) {
        {
            let mut items = lock(&self.items);
            let Some(item) = items.get_mut(&id) else { return };
            let run = item.run.take();
            if let Some(shared) = run.as_ref().and_then(|r| r.shared.as_ref()) {
                item.segs = shared.segments();
            }
            // Keep a stopped video download's progress visible (and saved) until it resumes.
            if let Some(m) = run.as_ref().and_then(|r| r.media.as_ref()) {
                let (done, total) = (m.downloaded.load(Ordering::Relaxed), m.total.load(Ordering::Relaxed));
                if done > 0 {
                    item.segs = vec![Seg { start: 0, end: total.max(done), pos: done }];
                    item.rec.total = Some(total.max(done));
                }
                if let Some(title) = lock(&m.title).clone() {
                    let audio = item.rec.media.as_ref().is_some_and(|q| q.audio);
                    item.rec.file_name = format!("{}.{}", filename::sanitize(&title), if audio { "mp3" } else { "mp4" });
                }
            }
            let r = &mut item.rec;
            match outcome {
                Outcome::Completed { file_name, total, warning } => {
                    r.state = State::Completed;
                    r.file_name = file_name;
                    r.total = Some(total);
                    r.completed_at = Some(now());
                    r.error = warning;
                }
                Outcome::Cancelled => r.state = run.as_ref().map_or(State::Paused, |r| r.stop_as),
                Outcome::Failed(message) => {
                    r.state = State::Error;
                    r.error = Some(message);
                }
            }
            if item.rec.state == State::Error {
                let message = item.rec.error.clone().unwrap_or_default();
                let refresh = item.rec.media.as_ref().and_then(|m| m.refresh.clone());
                let old = item.rec.media.as_ref().is_some_and(|m| now() - m.resolved_at > FRESH_FOR);
                if let Some(info) = refresh.filter(|_| old && item.refreshes < MAX_REFRESHES && link_problem(&message)) {
                    // Probably an expired address: wait in the queue for a fresh one.
                    item.rec.state = State::Queued;
                    item.rec.error = None;
                    self.ask_refresh(item, info);
                } else if let Some(page) = item.rec.media.is_none().then(|| relink::page_of(&item.rec.url, &item.rec.headers)).flatten().filter(|_| {
                    !item.relinked && (link_problem(&message) || message.contains("web page instead")) && !self.closing.load(Ordering::SeqCst)
                }) {
                    // An expired signed link: the page it came from may list it with a new key.
                    item.relinked = true;
                    item.refreshing = true;
                    item.rec.error = Some(format!("{message} — looking for a new address on the page"));
                    self.relink(item, page, message);
                } else if transient(&message) && item.retries < AUTO_RETRIES && !self.closing.load(Ordering::SeqCst) {
                    item.retries += 1;
                    let wait = 15 * 3u64.pow(item.retries - 1);
                    item.rec.error = Some(format!("{message} — trying again in {wait} s"));
                    self.retry_later(id, item.retries, Duration::from_secs(wait));
                }
            }
            if item.rec.state == State::Completed && !item.on_done.is_empty() {
                let action = std::mem::take(&mut item.on_done);
                (self.emit)(Event::Done { id, action });
            }
            let segs: &[Seg] = if item.rec.resumable { &item.segs } else { &[] };
            let _ = lock(&self.db).save_segments(id, segs);
            self.save_and_emit(item);
        }
        self.schedule();
    }

    fn tick(self: &Arc<Self>, n: u32) {
        let mut updates = Vec::new();
        let mut persist = Vec::new();
        let mut limited = Vec::new();
        {
            let mut items = lock(&self.items);
            for item in items.values_mut() {
                let resumable = item.rec.resumable;
                let Some(run) = item.run.as_mut() else { continue };
                let bytes = match (&run.shared, &run.media) {
                    (Some(s), _) => s.downloaded(),
                    (None, Some(m)) => m.downloaded.load(Ordering::Relaxed),
                    _ => continue,
                };
                if let Some(m) = run.media.as_ref() {
                    let wait = m.server_wait.load(Ordering::Relaxed);
                    if wait > 60 && !item.limit_reported {
                        item.limit_reported = true;
                        limited.push((item.rec.id, wait));
                    }
                }
                let now = Instant::now();
                let since = run.samples.back().map(|(t, _)| (now - *t).as_secs_f64());
                run.samples.push_back((now, bytes));
                while run.samples.front().is_some_and(|(t, _)| now - *t > SPEED_WINDOW) {
                    run.samples.pop_front();
                }
                let (t0, b0) = run.samples[0];
                let span = (now - t0).as_secs_f64();
                if let (Some(dt), true) = (since, span > 0.0) {
                    let avg = bytes.saturating_sub(b0) as f64 / span;
                    run.speed = if run.speed == 0.0 {
                        avg
                    } else {
                        let jump = (avg - run.speed).abs() > run.speed * SPEED_JUMP;
                        let tau = if jump { SPEED_CATCH_UP } else { SPEED_GLIDE };
                        run.speed + (1.0 - (-dt / tau).exp()) * (avg - run.speed)
                    };
                }
                if let Some(shared) = run.shared.clone().filter(|_| resumable && n % PERSIST_EVERY == 0) {
                    run.snapshots.push_back((now, shared.segments()));
                    while run.snapshots.get(1).is_some_and(|(t, _)| now - *t >= PERSIST_LAG) {
                        run.snapshots.pop_front();
                    }
                    if let Some((_, segs)) = run.snapshots.front().filter(|(t, _)| now - *t >= PERSIST_LAG) {
                        persist.push((item.rec.id, shared, segs.clone()));
                    }
                }
                updates.push(info(item));
            }
        }
        if !updates.is_empty() {
            (self.emit)(Event::Updated(updates));
        }
        for (id, wait) in limited {
            (self.emit)(Event::RateLimited { id, wait });
        }
        if !persist.is_empty() {
            let inner = self.clone();
            self.rt.spawn_blocking(move || inner.persist(persist));
        }
    }

    /// Records positions taken `PERSIST_LAG` ago (see there).
    fn persist(&self, list: Vec<(i64, Arc<Shared>, Vec<Seg>)>) {
        for (id, shared, segs) in list {
            let items = lock(&self.items);
            let still_running = items
                .get(&id)
                .and_then(|i| i.run.as_ref())
                .and_then(|r| r.shared.as_ref())
                .is_some_and(|s| Arc::ptr_eq(s, &shared));
            if still_running {
                let _ = lock(&self.db).save_segments(id, &segs);
            }
        }
    }
}

async fn ticker(inner: Weak<Inner>) {
    let mut interval = tokio::time::interval(TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut n: u32 = 0;
    loop {
        interval.tick().await;
        let Some(inner) = inner.upgrade() else { break };
        n = n.wrapping_add(1);
        inner.tick(n);
    }
}

#[cfg(test)]
mod tests {
    use super::server_of;

    #[test]
    fn server_is_registrable_domain() {
        assert_eq!(server_of("https://cdn1.example.com/a.mp4"), server_of("https://cdn2.example.com/b.mp4"));
        assert_eq!(server_of("https://www.nowtv.com.tr/x"), "nowtv.com.tr");
        assert_ne!(server_of("https://www.nowtv.com.tr/x"), server_of("https://www.trt.com.tr/y"));
        assert_eq!(server_of("http://10.0.0.5:8080/f"), "10.0.0.5");
    }
}
