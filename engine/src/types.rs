use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Queued,
    Downloading,
    Paused,
    Completed,
    Error,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Downloading => "downloading",
            State::Paused => "paused",
            State::Completed => "completed",
            State::Error => "error",
        }
    }

    pub fn parse(s: &str) -> State {
        match s {
            "queued" => State::Queued,
            "downloading" => State::Downloading,
            "completed" => State::Completed,
            "error" => State::Error,
            _ => State::Paused,
        }
    }
}

/// Byte range `[start, end)` of which `[start, pos)` is already on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Seg {
    pub start: u64,
    pub end: u64,
    pub pos: u64,
}

impl Seg {
    pub fn done(&self) -> u64 {
        self.pos - self.start
    }
}

/// Persistent description of one download.
#[derive(Clone, Debug)]
pub struct Record {
    pub id: i64,
    pub url: String,
    pub file_name: String,
    /// True once the name is final (chosen by the user or taken from the server).
    pub name_fixed: bool,
    pub dir: String,
    pub total: Option<u64>,
    pub state: State,
    pub error: Option<String>,
    pub resumable: bool,
    /// True once the `.mgpart` file has been created.
    pub started: bool,
    /// ETag or Last-Modified, sent as If-Range so a changed file is not mixed with old data.
    pub validator: Option<String>,
    pub headers: Vec<(String, String)>,
    /// Set for downloads done by yt-dlp.
    pub media: Option<crate::media::MediaRequest>,
    pub created_at: i64,
    pub completed_at: Option<i64>,
    pub position: i64,
    /// In a download queue ("Download Later"), started by the scheduler.
    pub later: bool,
    /// Which queue when `later`: 0 = main download queue, else `Queue::id`.
    pub queue: i64,
    /// This download's own speed limit in KB/s (0 = none), kept across stop and resume.
    pub speed_limit_kb: u64,
    /// The finished file's checksum, `<algorithm>:<hex>` (the user's), or `server:<algorithm>:<hex>`
    /// (the server's, only a warning when it differs).
    pub checksum: Option<String>,
}

/// Snapshot sent to the user interface.
#[derive(Clone, Debug, Serialize)]
pub struct DownloadInfo {
    pub id: i64,
    pub url: String,
    pub file_name: String,
    pub dir: String,
    pub total: Option<u64>,
    /// Downloaded through yt-dlp (site page, stream or audio extraction).
    pub video: bool,
    /// In a download queue.
    pub later: bool,
    /// Which queue (0 = main download queue).
    pub queue: i64,
    /// Own speed limit in KB/s (0 = none).
    pub speed_limit_kb: u64,
    /// The page the download came from (video page or Referer; "" if unknown).
    pub page: String,
    /// What happens when it finishes: "", "open", "folder", "sleep", "shutdown".
    pub on_done: String,
    /// Waits for its new address from the browser ("Refresh download address").
    pub awaiting: bool,
    pub downloaded: u64,
    pub state: State,
    pub error: Option<String>,
    pub resumable: bool,
    /// Bytes per second.
    pub speed: u64,
    pub connections: usize,
    pub segments: Vec<Seg>,
    /// Aligned with `segments`: a connection is receiving data for that segment.
    pub active: Vec<bool>,
    /// The own video downloader's connections in this run: bytes each has received, and
    /// whether it is receiving now. Empty for other downloads.
    pub lanes: Vec<(u64, bool)>,
    /// All data is in; the parts (video and audio) are being joined into the file.
    pub joining: bool,
    pub created_at: i64,
    pub completed_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    pub download_dir: String,
    pub max_concurrent: usize,
    pub connections: usize,
    /// Show the small progress window when a download starts.
    #[serde(default = "yes")]
    pub show_progress: bool,
    /// Save into Video, Music, Compressed, ... subfolders like IDM.
    #[serde(default = "yes")]
    pub category_folders: bool,
    /// Start hidden in the tray when Windows starts.
    #[serde(default = "yes")]
    pub start_with_windows: bool,
    /// Show "Download complete" when a download finishes.
    #[serde(default = "yes")]
    pub show_complete: bool,
    /// Speed limiter: on/off and the limit in KB/s.
    #[serde(default)]
    pub speed_limit_on: bool,
    #[serde(default = "default_limit")]
    pub speed_limit_kb: u64,
    /// Offer copied download links ("Download File Info").
    #[serde(default = "yes")]
    pub clipboard_monitor: bool,
    #[serde(default)]
    pub schedule: Schedule,
    /// Downloads of the main queue running at the same time (IDM's queue setting).
    #[serde(default = "one")]
    pub queue_concurrent: usize,
    /// IP rotation: video downloads leave through a pool of HTTP proxies, one per connection.
    #[serde(default)]
    pub proxy_rotation: bool,
    /// Proxies pasted by the user, one per line.
    #[serde(default)]
    pub proxy_list: String,
    /// Where the list comes from: a URL that returns it (Webshare's download link) or a file.
    #[serde(default)]
    pub proxy_source: String,
    /// The user was asked once whether to use proxies when a server limited their IP.
    #[serde(default)]
    pub proxy_asked: bool,
    /// Queues besides the main one (which uses `schedule` and `queue_concurrent`).
    #[serde(default)]
    pub queues: Vec<Queue>,
    /// Sites whose downloads the browser keeps (IDM's "Don't start downloading automatically
    /// from the following sites"): host names, `*` allowed; a name covers its subdomains.
    #[serde(default)]
    pub capture_exceptions: Vec<String>,
    /// IDM's site categories: files from these sites (the page or the file's server) are
    /// saved to the given folder instead of the category folder.
    #[serde(default)]
    pub site_folders: Vec<SiteFolder>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SiteFolder {
    /// Host name, `*` allowed; covers subdomains (like `capture_exceptions`).
    pub site: String,
    pub dir: String,
}

/// True when `host` is covered by one of the exception `patterns` (see `capture_exceptions`).
pub fn site_excepted(patterns: &[String], host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    patterns.iter().map(|p| p.trim().trim_start_matches("www.").to_ascii_lowercase()).filter(|p| !p.is_empty()).any(|p| {
        if p.contains('*') {
            glob(&p, &host)
        } else {
            host == p || host.ends_with(&format!(".{p}"))
        }
    })
}

fn glob(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((head, rest)) => {
            text.starts_with(head) && (0..=text.len() - head.len()).any(|i| text.is_char_boundary(head.len() + i) && glob(rest, &text[head.len() + i..]))
        }
    }
}

impl Settings {
    /// Downloads of queue `q` running at the same time, per server.
    pub fn queue_limit(&self, q: i64) -> usize {
        let n = if q == 0 { self.queue_concurrent } else { self.queues.iter().find(|x| x.id == q).map_or(1, |x| x.concurrent) };
        n.max(1)
    }
}

/// One of IDM's extra download queues, with a scheduler of its own.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Queue {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub schedule: Schedule,
    #[serde(default = "one")]
    pub concurrent: usize,
}

fn one() -> usize {
    1
}

fn default_limit() -> u64 {
    1024
}

/// IDM's scheduler for the main download queue.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Schedule {
    pub start_on: bool,
    /// "HH:MM"
    pub start_at: String,
    pub stop_on: bool,
    pub stop_at: String,
    /// Monday = 0 … Sunday = 6; empty = every day.
    pub days: Vec<u8>,
    /// What to do when the queue has finished: "none", "exit", "sleep", "shutdown".
    pub when_done: String,
}

impl Default for Schedule {
    fn default() -> Self {
        Schedule {
            start_on: false,
            start_at: "02:00".into(),
            stop_on: false,
            stop_at: "07:00".into(),
            days: Vec::new(),
            when_done: "none".into(),
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        let dir = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_default();
        Settings { download_dir: dir.to_string_lossy().into_owned(), max_concurrent: 3,
            connections: 8,
            show_progress: true,
            category_folders: true,
            start_with_windows: true,
            show_complete: true,
            speed_limit_on: false,
            speed_limit_kb: default_limit(),
            clipboard_monitor: true,
            queue_concurrent: 1,
            proxy_rotation: false,
            proxy_list: String::new(),
            proxy_source: String::new(),
            proxy_asked: false,
            queues: Vec::new(),
            capture_exceptions: Vec::new(),
            site_folders: Vec::new(),
            schedule: Schedule::default(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AddRequest {
    pub url: String,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// When false the download is added paused (and waits in the main queue).
    #[serde(default = "yes")]
    pub start: bool,
    /// Put into the main download queue even when it starts right away.
    #[serde(default)]
    pub queue: bool,
    /// The file's checksum as the user typed it (see `parse_checksum`); the download fails if
    /// the finished file does not match it.
    #[serde(default)]
    pub checksum: Option<String>,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug)]
pub enum Event {
    Updated(Vec<DownloadInfo>),
    Removed(i64),
    /// The stream address of a download must be found again (it expired or is about to):
    /// `info` is what the browser extension needs for that (`MediaRequest::refresh`).
    Refresh { id: i64, info: serde_json::Value },
    /// The server limits the user's IP and made the download wait this many seconds
    /// (reported once per download run, only for waits over a minute).
    RateLimited { id: i64, wait: u64 },
    /// A download finished that had an action for its completion ("Options on completion").
    Done { id: i64, action: String },
}

#[cfg(test)]
mod tests {
    use super::site_excepted;

    #[test]
    fn site_exceptions() {
        let p = vec!["example.com".to_string(), "*.cdn-*.net".to_string(), "www.other.org".to_string()];
        assert!(site_excepted(&p, "example.com"));
        assert!(site_excepted(&p, "dl.example.com"));
        assert!(!site_excepted(&p, "badexample.com"));
        assert!(site_excepted(&p, "a.cdn-7.net"));
        assert!(!site_excepted(&p, "cdn-7.net"));
        assert!(site_excepted(&p, "other.org"));
        assert!(!site_excepted(&[], "example.com"));
    }
}
