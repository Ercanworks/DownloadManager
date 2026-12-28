//! Video and audio through yt-dlp: analysis (real qualities, like IDM's download panel)
//! and downloading of site pages, HLS/DASH streams and audio extraction.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::download::{lock, Outcome};
use crate::filename;
use crate::tools::{self, CREATE_NO_WINDOW};

/// What the browser extension sends for a video (field names match the extension).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MediaRequest {
    pub url: String,
    /// "page" = let the site extractor handle the page, "media" = a stream or file URL.
    #[serde(default)]
    pub kind: String,
    /// "HLS", "DASH", "HDS" or "File" for media found on the network.
    #[serde(default)]
    pub stream: String,
    #[serde(default)]
    pub page_url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub referer: String,
    #[serde(default)]
    pub user_agent: String,
    #[serde(default)]
    pub cookies: Vec<Cookie>,
    /// The player's copy of the master playlist (some URLs work only once).
    #[serde(default)]
    pub manifest: Option<String>,
    #[serde(default)]
    pub manifest_url: Option<String>,
    #[serde(default)]
    pub selector: Option<String>,
    #[serde(default)]
    pub audio: bool,
    #[serde(default)]
    pub impersonate: bool,
    #[serde(default)]
    pub container: Option<String>,
    /// Resolution picked in the panel (used by the own HLS downloader).
    #[serde(default)]
    pub height: Option<u64>,
    /// Name and folder chosen in the "Download File Info" dialog.
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub dir: Option<String>,
    /// How the extension finds this stream again (episode page, quality, learned clicks).
    /// Stream addresses often expire; with this, a download waiting in the queue gets a
    /// fresh one before it starts, and one that fails gets a fresh one once or twice.
    #[serde(default)]
    pub refresh: Option<Value>,
    /// When the stream address was captured (unix seconds).
    #[serde(default)]
    pub resolved_at: i64,
    /// File size the browser already saw (Content-Length): the menu has it even when the
    /// server is too slow for a full analysis.
    #[serde(default)]
    pub known_size: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Cookie {
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub secure: bool,
    #[serde(default, rename = "expirationDate")]
    pub expiration_date: f64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: String,
}

static FILE_EXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.(mp4|webm|mkv|flv|mov|m4v|avi|3gp|mp3|m4a|ogg|opus|wav|flac)$").unwrap());
static BOT_CHECK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)cloudflare|impersonat|anti-bot|HTTP Error 403").unwrap());

impl MediaRequest {
    /// A plain file the HTTP engine can download itself (faster, resumable, multi-connection).
    pub fn is_plain_file(&self) -> bool {
        if self.audio || self.kind == "page" || self.selector.is_some() {
            return false;
        }
        self.stream == "File" || reqwest::Url::parse(&self.url).is_ok_and(|u| FILE_EXT.is_match(u.path()))
    }

    /// Cookie header value for `url` built from the browser's cookies.
    pub fn cookie_header(&self, url: &str) -> String {
        let host = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)).unwrap_or_default();
        self.cookies
            .iter()
            .filter(|c| {
                let domain = c.domain.to_ascii_lowercase();
                let bare = domain.trim_start_matches('.');
                host == bare || (domain.starts_with('.') && host.ends_with(&format!(".{bare}")))
            })
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Headers for the HTTP engine.
    pub fn http_headers(&self) -> Vec<(String, String)> {
        let mut h = Vec::new();
        if !self.referer.is_empty() {
            h.push(("Referer".into(), self.referer.clone()));
        }
        if !self.user_agent.is_empty() {
            h.push(("User-Agent".into(), self.user_agent.clone()));
        }
        let cookie = self.cookie_header(&self.url);
        if !cookie.is_empty() {
            h.push(("Cookie".into(), cookie));
        }
        h
    }
}

/// Temporary files (cookies.txt, playlist copy) removed when dropped.
struct TempFiles(Vec<PathBuf>);

impl Drop for TempFiles {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The page the media was found on, for the finished file's Mark-of-the-Web.
pub(crate) fn referrer(req: &MediaRequest) -> &str {
    if req.page_url.is_empty() { &req.referer } else { &req.page_url }
}

fn temp_file(dir: &Path, prefix: &str, ext: &str) -> PathBuf {
    let n: u64 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    dir.join(format!("{prefix}-{}-{n}.{ext}", std::process::id()))
}

/// Netscape cookies.txt for yt-dlp.
fn write_cookie_file(dir: &Path, cookies: &[Cookie]) -> Option<PathBuf> {
    let lines: Vec<String> = cookies
        .iter()
        .filter(|c| !c.domain.is_empty() && !c.name.is_empty())
        .map(|c| {
            [
                c.domain.clone(),
                if c.domain.starts_with('.') { "TRUE" } else { "FALSE" }.into(),
                if c.path.is_empty() { "/".into() } else { c.path.clone() },
                if c.secure { "TRUE" } else { "FALSE" }.into(),
                (c.expiration_date as i64).to_string(),
                c.name.clone(),
                c.value.clone(),
            ]
            .join("\t")
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    let path = temp_file(dir, "cookies", "txt");
    std::fs::write(&path, format!("# Netscape HTTP Cookie File\n{}\n", lines.join("\n"))).ok()?;
    Some(path)
}

static AUDIO_GROUP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"#EXT-X-MEDIA:[^\n]*"#).unwrap());
static GROUP_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"GROUP-ID="([^"]+)""#).unwrap());
static AUDIO_ATTR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"AUDIO="([^"]+)""#).unwrap());
static URI_ATTR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"URI="([^"]+)""#).unwrap());

/// Saves the master playlist the player received as a local file yt-dlp can read, with
/// absolute URLs. Variants whose sound is a separate audio playlist get a video-only
/// CODECS attribute; without it yt-dlp takes them as video+audio and downloads them silent.
fn write_manifest_file(dir: &Path, req: &MediaRequest) -> Option<PathBuf> {
    let text = req.manifest.as_deref().filter(|t| t.contains("#EXT-X-STREAM-INF"))?;
    let base = reqwest::Url::parse(req.manifest_url.as_deref().unwrap_or(&req.url)).ok()?;
    let separate_audio: Vec<String> = AUDIO_GROUP
        .find_iter(text)
        .map(|m| m.as_str())
        .filter(|l| l.contains("TYPE=AUDIO") && l.contains("URI="))
        .filter_map(|l| GROUP_ID.captures(l).map(|c| c[1].to_string()))
        .collect();
    let absolute = |s: &str| base.join(s).map(|u| u.to_string()).unwrap_or_else(|_| s.to_string());
    let mut out = Vec::new();
    for line in text.lines().map(str::trim) {
        let mut line = if !line.is_empty() && !line.starts_with('#') { absolute(line) } else { line.to_string() };
        if line.starts_with("#EXT-X-STREAM-INF") && !line.contains("CODECS=") {
            if let Some(g) = AUDIO_ATTR.captures(&line).map(|c| c[1].to_string()) {
                if separate_audio.contains(&g) {
                    line.push_str(",CODECS=\"avc1.640028\"");
                }
            }
        }
        out.push(URI_ATTR.replace_all(&line, |c: &regex::Captures| format!("URI=\"{}\"", absolute(&c[1]))).into_owned());
    }
    let path = temp_file(dir, "playlist", "m3u8");
    std::fs::write(&path, out.join("\n") + "\n").ok()?;
    Some(path)
}

fn work_dir() -> PathBuf {
    let dir = std::env::temp_dir().join("DownloadManager");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// yt-dlp options shared by analysis and download; returns the temp files to keep alive.
fn common_args(args: &mut Vec<OsString>, req: &MediaRequest, impersonate: bool) -> TempFiles {
    let dir = work_dir();
    let mut temps = Vec::new();
    let mut push = |a: &dyn AsRef<std::ffi::OsStr>| args.push(a.as_ref().to_os_string());
    push(&"--no-playlist");
    push(&"--no-colors");
    for a in tools::js_runtime_args() {
        push(&a);
    }
    if let Some(ffmpeg) = tools::ffmpeg() {
        push(&"--ffmpeg-location");
        push(&ffmpeg);
    }
    if impersonate {
        push(&"--impersonate");
        push(&"chrome");
    }
    if !req.referer.is_empty() {
        push(&"--add-header");
        push(&format!("Referer:{}", req.referer));
    }
    if !req.user_agent.is_empty() {
        push(&"--add-header");
        push(&format!("User-Agent:{}", req.user_agent));
    }
    if let Some(c) = write_cookie_file(&dir, &req.cookies) {
        push(&"--cookies");
        push(&c);
        temps.push(c);
    }
    match write_manifest_file(&dir, req) {
        Some(m) => {
            push(&"--enable-file-urls");
            push(&"--");
            push(&tools::file_url(&m));
            temps.push(m);
        }
        None => {
            push(&"--");
            push(&req.url);
        }
    }
    TempFiles(temps)
}

/// Builds an argument list: `args!["-J", path, ...]`.
macro_rules! args {
    ($($a:expr),* $(,)?) => { vec![$(OsString::from($a)),*] };
}

/// yt-dlp names a copied playlist after its temporary file ("playlist-<pid>-<time>"); that is no title.
fn real_title(title: &str) -> &str {
    let temp = title.strip_prefix("playlist-").is_some_and(|r| r.chars().all(|c| c.is_ascii_digit() || c == '-'));
    if temp { "" } else { title }
}

/// The meaningful line of a yt-dlp failure.
fn error_line(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let line = lines.iter().rev().find(|l| l.contains("ERROR")).or(lines.last()).copied().unwrap_or("yt-dlp failed");
    let line = line.replace("ERROR: ", "");
    let line = Regex::new(r"\s*\(caused by .*$").unwrap().replace(&line, "");
    let line = Regex::new(r"^\[[\w:]+\]\s*").unwrap().replace(&line, "");
    line.chars().take(300).collect()
}

// ---------------------------------------------------------------- analysis

fn size_text(n: f64) -> String {
    if n >= 1024f64.powi(3) {
        format!("{:.2} GB", n / 1024f64.powi(3))
    } else if n >= 1024f64.powi(2) {
        format!("{:.1} MB", n / 1024f64.powi(2))
    } else {
        format!("{:.1} KB", n / 1024.0)
    }
}

/// IDM-style option text: "MP4 1920x1080 (275.0 MB)".
fn label(ext: &str, width: Option<u64>, height: Option<u64>, size: Option<f64>, approx: bool, extra: &str) -> String {
    let mut text = if ext.is_empty() { "VIDEO".to_string() } else { ext.to_uppercase() };
    match (width.filter(|&w| w > 0), height.filter(|&h| h > 0)) {
        (Some(w), Some(h)) => text.push_str(&format!(" {w}x{h}")),
        (None, Some(h)) => text.push_str(&format!(" {h}p")),
        _ => {}
    }
    if !extra.is_empty() {
        text.push_str(&format!(" {extra}"));
    }
    if let Some(s) = size.filter(|&s| s > 0.0) {
        text.push_str(&format!(" ({}{})", if approx { "~" } else { "" }, size_text(s)));
    }
    text
}

/// Readable video codec name from a codec string ("avc1.640028,mp4a.40.2" -> "H.264",
/// ffprobe "hevc" -> "H.265"); empty when no video codec is named.
fn video_codec(codecs: &str) -> String {
    for c in codecs.split(',').map(|c| c.trim().to_ascii_lowercase()) {
        let base = c.split('.').next().unwrap_or("");
        let name = match base {
            "avc1" | "avc3" | "h264" => "H.264",
            "hvc1" | "hev1" | "hevc" | "h265" => "H.265",
            "vp09" | "vp9" => "VP9",
            "vp08" | "vp8" => "VP8",
            "av01" | "av1" => "AV1",
            "" | "none" | "mp4a" | "aac" | "opus" | "vorbis" | "mp3" | "ac-3" | "ec-3" | "ac3" | "eac3" | "flac" => continue,
            other => return other.to_uppercase(),
        };
        return name.to_string();
    }
    String::new()
}

fn num(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(Value::as_f64).filter(|n| *n > 0.0)
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Origin + path: the key the extension uses for a detected stream.
fn stream_id(url: &str) -> Option<String> {
    // Like the extension's `origin + pathname`: the port stays unless it is the default one.
    let u = reqwest::Url::parse(url).ok()?;
    u.host_str()?;
    Some(format!("{}{}", u.origin().ascii_serialization(), u.path()))
}

/// One option per resolution (MP4 preferred, then the highest bitrate) plus MP3.
fn options(formats: &[Value], duration: Option<f64>) -> Vec<Value> {
    let formats: Vec<&Value> = formats.iter().filter(|f| !text(f, "format_id").is_empty() && text(f, "ext") != "mhtml").collect();
    let is_audio = |f: &Value| text(f, "vcodec") == "none" && text(f, "acodec") != "none";
    let best_audio = formats
        .iter()
        .filter(|f| is_audio(f))
        .max_by(|a, b| {
            let r = |f: &Value| num(f, "abr").or(num(f, "tbr")).unwrap_or(0.0);
            r(a).total_cmp(&r(b))
        })
        .copied();
    let mut videos: Vec<&Value> = formats.iter().filter(|f| text(f, "vcodec") != "none").copied().collect();
    // Formats without a resolution next to real ones are audio with an unknown video codec.
    if videos.iter().any(|f| num(f, "height").is_some()) {
        videos.retain(|f| num(f, "height").is_some());
    }

    // A plain file before a stream of the same picture (like yt-dlp's own order): it has an
    // exact size and downloads in parallel ranges. A stream's bitrate is its peak, not comparable.
    let rank = |f: &Value| (text(f, "ext") == "mp4", text(f, "protocol") == "https", num(f, "tbr").unwrap_or(0.0));
    let mut by_height: BTreeMap<u64, &Value> = BTreeMap::new();
    for f in &videos {
        let h = num(f, "height").unwrap_or(0.0) as u64;
        let better = by_height.get(&h).is_none_or(|old| rank(f) > rank(old));
        if better {
            by_height.insert(h, f);
        }
    }

    let mut out = Vec::new();
    for (&h, f) in by_height.iter().rev() {
        let id = text(f, "format_id");
        let hls = text(f, "protocol").starts_with("m3u8");
        let acodec = text(f, "acodec");
        let video_only = best_audio.is_some() && (acodec == "none" || (hls && acodec.is_empty()));
        let (selector, ext) = if video_only {
            let s = if text(f, "ext") == "mp4" { format!("{id}+ba[ext=m4a]/{id}+ba/{id}") } else { format!("{id}+ba/{id}") };
            (s, "mp4".to_string())
        } else {
            (id.to_string(), if hls { "mp4".into() } else { text(f, "ext").to_string() })
        };
        let audio_kbps = best_audio.and_then(|a| num(a, "abr").or(num(a, "tbr"))).unwrap_or(0.0);
        let kbps = num(f, "tbr").unwrap_or(0.0) + if video_only { audio_kbps } else { 0.0 };
        let mut size = num(f, "filesize").or(num(f, "filesize_approx"));
        let mut approx = num(f, "filesize").is_none();
        if let (Some(s), true) = (size, video_only) {
            size = Some(s + best_audio.and_then(|a| num(a, "filesize").or(num(a, "filesize_approx"))).unwrap_or(0.0));
        }
        if size.is_none() && kbps > 0.0 {
            if let Some(d) = duration {
                size = Some(kbps * 1000.0 / 8.0 * d);
                approx = true;
            }
        }
        let height = (h > 0).then_some(h);
        let width = num(f, "width").map(|w| w as u64);
        out.push(json!({
            "label": label(&ext, width, height, size, approx, &video_codec(text(f, "vcodec"))),
            "selector": selector, "height": h, "size": size, "ext": ext,
        }));
    }
    if best_audio.is_some() || !videos.is_empty() {
        let size = best_audio.and_then(|a| num(a, "filesize").or(num(a, "filesize_approx")));
        out.push(json!({ "label": label("mp3", None, None, size, true, "audio"), "selector": null, "audio": true, "size": size, "ext": "mp3" }));
    }
    out
}

async fn fetch_text(client: &Client, url: &str, req: &MediaRequest) -> Option<String> {
    let mut rb = client.get(url).timeout(Duration::from_secs(15));
    for (k, v) in req.http_headers() {
        rb = rb.header(k, v);
    }
    let resp = rb.send().await.ok()?;
    let bytes = resp.bytes().await.ok()?;
    Some(String::from_utf8_lossy(&bytes[..bytes.len().min(3_000_000)]).into_owned())
}

/// yt-dlp does not report the length of bare HLS/DASH streams; read it from the playlist.
async fn manifest_duration(client: &Client, url: &str, req: &MediaRequest) -> Option<f64> {
    let text = fetch_text(client, url, req).await?;
    if text.contains("#EXTINF") {
        if !text.contains("#EXT-X-ENDLIST") {
            return None; // live
        }
        let re = Regex::new(r"#EXTINF:\s*([\d.]+)").unwrap();
        let total: f64 = re.captures_iter(&text).filter_map(|c| c[1].parse::<f64>().ok()).sum();
        return (total > 0.0).then_some(total);
    }
    let re = Regex::new(r#"mediaPresentationDuration="PT(?:([\d.]+)H)?(?:([\d.]+)M)?(?:([\d.]+)S)?""#).unwrap();
    let c = re.captures(&text)?;
    let part = |i| c.get(i).and_then(|m| m.as_str().parse::<f64>().ok()).unwrap_or(0.0);
    let total = part(1) * 3600.0 + part(2) * 60.0 + part(3);
    (total > 0.0).then_some(total)
}

async fn ffprobe(url: &str, req: &MediaRequest) -> Result<Value, String> {
    ffprobe_within(url, req, Duration::from_secs(45)).await
}

async fn ffprobe_within(url: &str, req: &MediaRequest, limit: Duration) -> Result<Value, String> {
    let exe = tools::ffprobe().ok_or("ffprobe was not found (bin folder or PATH)")?;
    let mut cmd = Command::new(exe);
    cmd.args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"]).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    if !req.user_agent.is_empty() {
        cmd.arg("-user_agent").arg(&req.user_agent);
    }
    let headers: String = [("Referer", req.referer.clone()), ("Cookie", req.cookie_header(url))]
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    if !headers.is_empty() {
        cmd.arg("-headers").arg(headers);
    }
    cmd.arg(url);
    let out = tokio::time::timeout(limit, cmd.output())
        .await
        .map_err(|_| "Analysis timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let data: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    if data.get("format").is_none() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err.lines().last().unwrap_or("The file could not be read").chars().take(300).collect());
    }
    Ok(data)
}

async fn probe_file(req: &MediaRequest) -> Result<Value, String> {
    let path = reqwest::Url::parse(&req.url).map(|u| u.path().to_string()).unwrap_or_default();
    let path_ext = FILE_EXT.captures(&path).map(|c| c[1].to_string());
    // A slow server must not hold up the menu: with the size the browser saw, offer the file as is.
    let data = match ffprobe_within(&req.url, req, Duration::from_secs(8)).await {
        Ok(d) => d,
        Err(e) => {
            let Some(size) = req.known_size.filter(|&s| s > 0.0) else { return Err(e) };
            let ext = path_ext.unwrap_or_default();
            let opts = vec![json!({ "label": label(&ext, None, None, Some(size), false, ""), "selector": null, "size": size, "ext": ext })];
            return Ok(json!({ "title": "", "duration": null, "live": false, "options": opts, "variants": [], "via": "browser-size" }));
        }
    };
    let fmt = &data["format"];
    let streams = data["streams"].as_array().cloned().unwrap_or_default();
    let video = streams.iter().find(|s| text(s, "codec_type") == "video" && s["disposition"]["attached_pic"].as_i64() != Some(1));
    let has_audio = streams.iter().any(|s| text(s, "codec_type") == "audio");
    let ext = path_ext.unwrap_or_else(|| text(fmt, "format_name").split(',').next().unwrap_or("").to_string());
    let f = |k: &str| text(fmt, k).parse::<f64>().ok().filter(|n| *n > 0.0);
    let duration = f("duration");
    let height = video.and_then(|v| v["height"].as_u64());
    let width = video.and_then(|v| v["width"].as_u64());
    let mut opts = vec![json!({
        "label": label(&ext, width, height, f("size"), false, &video.map(|v| video_codec(text(v, "codec_name"))).unwrap_or_default()),
        "selector": null, "height": height, "size": f("size"), "ext": ext,
    })];
    if has_audio && video.is_some() {
        opts.push(json!({ "label": label("mp3", None, None, None, false, "audio"), "selector": null, "audio": true, "ext": "mp3" }));
    }
    Ok(json!({ "title": "", "duration": duration, "live": false, "options": opts, "variants": [], "via": "ffprobe-file" }))
}

async fn probe_ytdlp(client: &Client, req: &MediaRequest, impersonate: bool) -> Result<Value, String> {
    // A download of this video that starts meanwhile waits for this analysis.
    let _pending = is_youtube(req).then(|| Pending::start(&req.url));
    let mut args = args!["-J", "--no-warnings"];
    let _temps = common_args(&mut args, req, impersonate);
    let (code, lines) = crate::ytdlp::output(args, Duration::from_secs(90)).await?;
    let json_line = lines.iter().find(|l| l.starts_with('{'));
    if code != 0 || json_line.is_none() {
        return Err(error_line(&lines.join("
")));
    }
    let mut info: Value = serde_json::from_str(json_line.unwrap()).map_err(|_| "yt-dlp returned no data".to_string())?;
    if is_youtube(req) && text(&info, "_type") != "playlist" {
        remember_analysis(&req.url, json_line.unwrap());
    }
    drop(_pending);
    if text(&info, "_type") == "playlist" {
        info = info["entries"].as_array().and_then(|e| e.iter().find(|x| !x.is_null()).cloned()).ok_or("No video found on this page")?;
    }
    let mut formats = info["formats"].as_array().cloned().unwrap_or_else(|| vec![info.clone()]);
    let mut duration = num(&info, "duration");
    if duration.is_none() {
        if let Some(s) = formats.iter().find(|f| text(f, "protocol").starts_with("m3u8") || text(f, "protocol").starts_with("http_dash")) {
            let url = if text(s, "protocol").contains("m3u8") { text(s, "url") } else { s["manifest_url"].as_str().unwrap_or(&req.url) };
            duration = manifest_duration(client, url, req).await;
        }
    }
    // A bare variant playlist carries no resolution; read it from the stream itself.
    if formats.len() == 1 && num(&formats[0], "height").is_none() && text(&formats[0], "protocol").starts_with("m3u8") {
        let url = text(&formats[0], "url").to_string();
        if let Ok(data) = ffprobe(&url, req).await {
            if let Some(h) = data["streams"].as_array().and_then(|s| s.iter().find(|s| text(s, "codec_type") == "video")).and_then(|v| v["height"].as_u64()) {
                formats[0]["height"] = json!(h);
            }
        }
    }
    let mut variants: Vec<String> = formats.iter().filter_map(|f| stream_id(text(f, "url"))).collect();
    variants.sort();
    variants.dedup();
    Ok(json!({
        "title": real_title(text(&info, "title")),
        "duration": duration,
        "live": info["is_live"].as_bool().unwrap_or(false),
        "options": options(&formats, duration),
        "variants": variants,
        "via": if impersonate { "yt-dlp-impersonate" } else { "yt-dlp" },
    }))
}

/// A playlist fetched directly (None unless the server answers with a real playlist).
async fn fetch_playlist(client: &Client, url: &str, req: &MediaRequest) -> Option<String> {
    let mut rb = client.get(url).timeout(Duration::from_secs(8));
    for (k, v) in req.http_headers() {
        rb = rb.header(k, v);
    }
    let resp = rb.send().await.ok()?.error_for_status().ok()?;
    let text = String::from_utf8_lossy(&resp.bytes().await.ok()?).into_owned();
    text.trim_start().starts_with("#EXTM3U").then_some(text)
}

/// A single-quality playlist: length and size from the playlist and its first segment, the
/// resolution from that segment (ffprobe reads it from memory, not from the server).
async fn probe_hls_single(client: &Client, req: &MediaRequest, playlist: &str, base: &reqwest::Url) -> Option<Value> {
    let s = crate::hls::sample_media(client, req, playlist, base).await?;
    let video = ffprobe_bytes(&s.bytes).await;
    let (width, height, codec) = match &video {
        Some(v) => (v["width"].as_u64(), v["height"].as_u64(), video_codec(text(v, "codec_name"))),
        None => (None, None, String::new()),
    };
    let opts = vec![
        json!({
            "label": label("mp4", width, height, s.size, !s.exact, &codec),
            "selector": null, "height": height, "size": s.size, "ext": "mp4",
        }),
        json!({ "label": label("mp3", None, None, None, true, "audio"), "selector": null, "audio": true, "ext": "mp3" }),
    ];
    let ids: Vec<String> = stream_id(base.as_str()).into_iter().collect();
    Some(json!({ "title": "", "duration": s.duration, "live": false, "options": opts, "variants": ids, "via": "hls-single" }))
}

/// The video stream of a piece of media held in memory (None if ffprobe cannot read it).
async fn ffprobe_bytes(bytes: &[u8]) -> Option<Value> {
    use tokio::io::AsyncWriteExt;
    let mut cmd = Command::new(tools::ffprobe()?);
    cmd.args(["-v", "error", "-print_format", "json", "-show_streams", "-i", "pipe:0"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd.spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let data = bytes.to_vec();
    // Written on the side: ffprobe may stop reading (and close the pipe) once it knows enough.
    tokio::spawn(async move {
        let _ = stdin.write_all(&data).await;
    });
    let out = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output()).await.ok()?.ok()?;
    let data: Value = serde_json::from_slice(&out.stdout).ok()?;
    data["streams"].as_array()?.iter().find(|s| text(s, "codec_type") == "video").cloned()
}

/// HLS qualities read straight from the master playlist, without starting yt-dlp: the menu
/// answers in a moment, like IDM's. None = not a plain on-demand master; yt-dlp decides.
async fn probe_hls_quick(client: &Client, req: &MediaRequest) -> Option<Value> {
    let (text, base) = match req.manifest.as_deref().filter(|t| t.contains("#EXT-X-STREAM-INF")) {
        Some(t) => (t.to_string(), req.manifest_url.clone().unwrap_or_else(|| req.url.clone())),
        None => (fetch_playlist(client, &req.url, req).await?, req.url.clone()),
    };
    let base = reqwest::Url::parse(&base).ok()?;
    let (variants, audio) = crate::hls::parse_master(&text, &base);
    if variants.is_empty() && text.contains("#EXTINF") {
        return probe_hls_single(client, req, &text, &base).await;
    }
    if variants.is_empty() || variants.iter().any(|v| v.height.is_none()) {
        return None;
    }
    // The length, from the smallest variant (all have the same); no end = live.
    let smallest = variants.iter().min_by_key(|v| v.bandwidth)?;
    let media = fetch_playlist(client, smallest.uri.as_str(), req).await?;
    if !media.contains("#EXT-X-ENDLIST") && !media.contains("#EXT-X-PLAYLIST-TYPE:VOD") {
        return None;
    }
    let re = Regex::new(r"#EXTINF:\s*([\d.]+)").unwrap();
    let duration: f64 = re.captures_iter(&media).filter_map(|c| c[1].parse::<f64>().ok()).sum();
    if duration <= 0.0 {
        return None;
    }
    let mut by_height: BTreeMap<u64, &crate::hls::Variant> = BTreeMap::new();
    for v in &variants {
        let h = v.height.unwrap_or(0);
        if by_height.get(&h).is_none_or(|old| v.bandwidth > old.bandwidth) {
            by_height.insert(h, v);
        }
    }
    let mut opts: Vec<Value> = by_height
        .iter()
        .rev()
        .map(|(&h, v)| {
            let bps = if v.average > 0 { v.average } else { v.bandwidth };
            let size = (bps > 0).then(|| bps as f64 / 8.0 * duration);
            json!({
                "label": label("mp4", v.width, Some(h), size, true, &video_codec(&v.codecs)),
                "selector": null, "height": h, "size": size, "ext": "mp4",
            })
        })
        .collect();
    opts.push(json!({ "label": label("mp3", None, None, None, true, "audio"), "selector": null, "audio": true, "ext": "mp3" }));
    let mut ids: Vec<String> =
        variants.iter().map(|v| &v.uri).chain(audio.iter().map(|a| &a.uri)).filter_map(|u| stream_id(u.as_str())).collect();
    ids.sort();
    ids.dedup();
    Some(json!({ "title": "", "duration": duration, "live": false, "options": opts, "variants": ids, "via": "hls-master" }))
}

/// Lists the real qualities of a link. Returns `{error}` on failure (shown to the user).
pub async fn probe(client: &Client, req: &MediaRequest) -> Value {
    if req.kind == "media" && req.stream == "HLS" {
        if let Some(v) = probe_hls_quick(client, req).await {
            return v;
        }
    }
    let result = async {
        if req.stream == "File" || req.is_plain_file() {
            match probe_file(req).await {
                Ok(v) => return Ok(v),
                Err(e) if !BOT_CHECK.is_match(&e) && req.stream == "File" => return Err(e),
                Err(_) => {}
            }
        }
        match probe_ytdlp(client, req, false).await {
            Err(e) if BOT_CHECK.is_match(&e) => {
                // Blocked by a bot check: retry looking like a real browser and download the same way.
                let mut v = probe_ytdlp(client, req, true).await?;
                if let Some(opts) = v["options"].as_array_mut() {
                    for o in opts {
                        o["impersonate"] = json!(true);
                    }
                }
                Ok(v)
            }
            other => other,
        }
    }
    .await;
    result.unwrap_or_else(|e| json!({ "error": e }))
}

// ---------------------------------------------------------------- download

/// Progress of a yt-dlp download, read by the manager's ticker.
#[derive(Default)]
pub struct MediaProgress {
    /// Bytes of all files of this download (video + audio track).
    pub downloaded: AtomicU64,
    /// 0 = unknown.
    pub total: AtomicU64,
    pub title: Mutex<Option<String>>,
    /// Seconds the server made this download wait for its IP's request quota (the longest).
    pub server_wait: AtomicU64,
    /// Parts of the own downloader when their sizes are known (shown in "Show details"),
    /// and which of them a connection is receiving.
    pub segments: Mutex<Vec<crate::types::Seg>>,
    pub active: Mutex<Vec<bool>>,
    /// Connections of the own downloader: bytes received so far, receiving now.
    pub lanes: Mutex<Vec<(u64, bool)>>,
    /// Requests receiving data now (own downloader).
    pub connections: std::sync::atomic::AtomicUsize,
    /// Downloading is over; the parts are being joined (own downloader or yt-dlp's merger).
    pub joining: std::sync::atomic::AtomicBool,
}

pub(crate) struct MediaJob {
    /// The download's file name in the list (used when yt-dlp has no title).
    pub file_name: String,
    pub limiter: Arc<crate::limit::Limiter>,
    pub client: Client,
    pub connections: usize,
    pub timeout: Duration,
    pub id: i64,
    pub created_at: i64,
    pub dir: PathBuf,
    pub req: MediaRequest,
    pub cancel: CancellationToken,
    pub log_dir: PathBuf,
    pub parts_root: PathBuf,
    /// The extension can find a fresh stream address: when the address itself fails
    /// (refused, gone, unreachable), ask for that instead of trying yt-dlp on the old one.
    pub refreshable: bool,
    /// Leave through the IP-rotation proxy pool.
    pub rotate: bool,
}

/// Folder for yt-dlp's partial files; kept between runs so a resumed download continues.
/// Named with the creation time too: SQLite may give a removed download's id to a new one.
pub(crate) fn parts_dir(root: &Path, id: i64, created_at: i64) -> PathBuf {
    root.join(format!("job-{id}-{created_at}"))
}

/// Root of the partial files of one database (two databases never share job folders).
pub(crate) fn parts_root(db_path: &Path) -> PathBuf {
    // FNV-1a: stable across builds, so paused downloads find their files after an update.
    let hash = db_path.to_string_lossy().bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
    work_dir().join(format!("{hash:016x}"))
}

const PROGRESS: &str = "download:PROG|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(info.format_id)s";

pub(crate) async fn run(mut job: MediaJob, progress: Arc<MediaProgress>) -> Outcome {
    // IP rotation: every connection of this download through the next proxy of the pool.
    // HTTP/1.1, so parallel segments really are separate connections (and proxies).
    let mut proxy = None;
    if job.rotate {
        if let Some(url) = crate::rotator::url().await {
            // Cloudflare's clearance cookie belongs to the user's own IP: those hosts go direct.
            crate::rotator::add_direct(job.req.cookies.iter().filter(|c| c.name == "cf_clearance").map(|c| c.domain.clone()));
            let client = reqwest::Proxy::all(&url).ok().and_then(|p| {
                Client::builder()
                    .user_agent(concat!("DownloadManager/", env!("CARGO_PKG_VERSION")))
                    .http1_only()
                    // A new connection (so the next proxy) for every request
                    .pool_max_idle_per_host(0)
                    .proxy(p)
                    .connect_timeout(Duration::from_secs(30))
                    .pool_idle_timeout(Duration::from_secs(30))
                    .build()
                    .ok()
            });
            if let Some(c) = client {
                job.client = c;
                save_log(&job, "IP rotation: connections leave through the proxy pool");
                proxy = Some(url);
            }
        }
    }
    let proxy = proxy;
    if crate::hls::should_use(&job.req) {
        let params = crate::hls::Params {
            client: &job.client,
            req: &job.req,
            cancel: &job.cancel,
            timeout: job.timeout,
            connections: job.connections,
            parts: &parts_dir(&job.parts_root, job.id, job.created_at),
            log: Some(job.log_dir.join(format!("download-{}.log", job.id))),
            rotating: proxy.is_some(),
            dir: &job.dir,
            limiter: job.limiter.clone(),
        };
        match crate::hls::run(params, &progress).await {
            crate::hls::HlsResult::Done(outcome) => return outcome,
            crate::hls::HlsResult::Fallback(reason) if job.refreshable && address_failed(&reason) => {
                save_log(&job, &format!("Stream address failed ({reason}); asking for a fresh one"));
                return Outcome::Failed(format!("The download address no longer works ({reason})"));
            }
            crate::hls::HlsResult::Fallback(reason) => {
                save_log(&job, &format!("Own HLS downloader skipped ({reason}); using yt-dlp"));
                progress.downloaded.store(0, Ordering::Relaxed);
                progress.total.store(0, Ordering::Relaxed);
            }
        }
    }
    if is_youtube(&job.req) && !job.req.audio {
        if let Some(outcome) = youtube_direct(&job, &progress, proxy.as_deref()).await {
            return outcome;
        }
        progress.downloaded.store(0, Ordering::Relaxed);
        progress.total.store(0, Ordering::Relaxed);
    }
    let mut container = job.req.container.clone().unwrap_or_else(|| "mp4".into());
    let mut impersonate = job.req.impersonate;
    let mut retried = false;
    loop {
        match run_once(&job, &progress, &container, impersonate, proxy.as_deref()).await {
            Attempt::Done(outcome) => return outcome,
            Attempt::Failed { message, log } => {
                if !retried && !job.cancel.is_cancelled() {
                    // A codec that does not fit MP4: merge into MKV instead.
                    if container == "mp4" && Regex::new(r"(?i)merg|could not write header|conversion failed").unwrap().is_match(&log) {
                        container = "mkv".into();
                        retried = true;
                        continue;
                    }
                    if !impersonate && BOT_CHECK.is_match(&message) {
                        impersonate = true;
                        retried = true;
                        continue;
                    }
                }
                save_log(&job, &log);
                return Outcome::Failed(message);
            }
        }
    }
}

/// The stream address itself failed (not the stream's kind): refused, gone or unreachable.
fn address_failed(reason: &str) -> bool {
    ["HTTP 401", "HTTP 403", "HTTP 404", "HTTP 410", "error sending request", "playlist could not be read"].iter().any(|k| reason.contains(k))
}

/// The newest finished video/audio file in a folder (yt-dlp's output folder of one download).
fn newest_media_file(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| FILE_EXT.is_match(&format!(".{}", x.to_string_lossy()))))
        .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
}

enum Attempt {
    Done(Outcome),
    Failed { message: String, log: String },
}

/// Appends to the download's log (own HLS downloader's reason first, then yt-dlp's output).
fn save_log(job: &MediaJob, log: &str) {
    use std::io::Write;
    let _ = std::fs::create_dir_all(&job.log_dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(job.log_dir.join(format!("download-{}.log", job.id))) {
        let _ = writeln!(f, "----- {}\n{log}", job.req.url);
    }
}

/// yt-dlp's format selector for a video download.
fn video_selector(req: &MediaRequest) -> String {
    // No selector but a resolution: a quality from the quick HLS analysis the own
    // downloader could not fetch; yt-dlp keeps to the same resolution.
    req.selector.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| match req.height {
        Some(h) => format!("bv*[height<={h}]+ba/b[height<={h}]/bv*+ba/b"),
        None => "bv*[ext=mp4]+ba[ext=m4a]/b[ext=mp4]/bv*+ba/b".into(),
    })
}

fn is_youtube(req: &MediaRequest) -> bool {
    [&req.url, &req.page_url].iter().any(|u| {
        reqwest::Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)).is_some_and(|h| {
            ["youtube.com", "youtu.be", "youtube-nocookie.com"].iter().any(|d| h == *d || h.ends_with(&format!(".{d}")))
        })
    })
}

/// YouTube serves its files at full speed in ranges of this size (what its player asks for).
const YOUTUBE_CHUNK: u64 = 10 << 20;

/// The file addresses yt-dlp picks for this download (video first, then its audio) and the
/// User-Agent they were made for. Err = not plain files of known size (yt-dlp downloads it).
/// How long the quality menu's analysis is used for the download (YouTube's addresses last ~6 h).
const ANALYSIS_REUSE: Duration = Duration::from_secs(60 * 60);

/// The last analyses of YouTube pages, saved as yt-dlp's info JSON: the download picks its
/// files from it instead of asking YouTube again (~2 s less "Connecting").
static ANALYSES: LazyLock<Mutex<std::collections::HashMap<String, (std::time::Instant, PathBuf)>>> = LazyLock::new(Default::default);

/// YouTube analyses by video (the same video comes with `&t=`, `&list=`, as youtu.be, ...).
fn analysis_key(url: &str) -> String {
    let id = reqwest::Url::parse(url).ok().and_then(|u| {
        let v = u.query_pairs().find(|(k, _)| k == "v").map(|(_, v)| v.into_owned());
        let segs: Vec<String> = u.path_segments().map(|s| s.map(str::to_string).collect()).unwrap_or_default();
        v.or_else(|| match segs.as_slice() {
            [first, id, ..] if ["shorts", "live", "embed"].contains(&first.as_str()) => Some(id.clone()),
            [id] if u.host_str().is_some_and(|h| h.ends_with("youtu.be")) => Some(id.clone()),
            _ => None,
        })
    });
    id.filter(|i| !i.is_empty()).map(|i| format!("youtube:{i}")).unwrap_or_else(|| url.to_string())
}

/// Analyses running now (by `analysis_key`); removed when the analysis ends, however it ends.
static PENDING: LazyLock<Mutex<std::collections::HashSet<String>>> = LazyLock::new(Default::default);

struct Pending(String);

impl Pending {
    fn start(url: &str) -> Pending {
        let key = analysis_key(url);
        lock(&PENDING).insert(key.clone());
        Pending(key)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        lock(&PENDING).remove(&self.0);
    }
}

/// Waits (at most `limit`) for an analysis of this video that is running now.
async fn wait_for_analysis(url: &str, limit: Duration) {
    let key = analysis_key(url);
    let started = std::time::Instant::now();
    while lock(&PENDING).contains(&key) && started.elapsed() < limit {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn remember_analysis(url: &str, json: &str) {
    let url = &analysis_key(url);
    let hash = url.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
    let path = work_dir().join(format!("info-{hash:016x}.json"));
    if std::fs::create_dir_all(work_dir()).is_ok() && std::fs::write(&path, json).is_ok() {
        lock(&ANALYSES).insert(url.to_string(), (std::time::Instant::now(), path));
    }
}

fn recent_analysis(url: &str) -> Option<PathBuf> {
    let analyses = lock(&ANALYSES);
    let (at, path) = analyses.get(&analysis_key(url))?;
    (at.elapsed() < ANALYSIS_REUSE && path.is_file()).then(|| path.clone())
}

/// The formats a quality menu's selector ("299+ba[ext=m4a]/...") picks from an analysis, without
/// starting yt-dlp. None = another kind of selector, or its first choice is not there.
fn pick_formats(info: &Value, selector: &str) -> Option<Vec<Value>> {
    let first = selector.split('/').next()?;
    let (id, audio) = first.split_once('+').map_or((first, None), |(id, audio)| (id, Some(audio)));
    let formats = info["formats"].as_array()?;
    let video = formats.iter().find(|f| text(f, "format_id") == id && f["has_drm"] != true)?;
    let Some(audio) = audio else { return Some(vec![video.clone()]) };
    let ext = match audio {
        "ba" => None,
        "ba[ext=m4a]" => Some("m4a"),
        _ => return None,
    };
    if text(video, "acodec") != "none" {
        return None;
    }
    // yt-dlp lists the formats from worst to best.
    let sound = formats.iter().rev().find(|f| {
        text(f, "vcodec") == "none" && !matches!(text(f, "acodec"), "none" | "") && f["has_drm"] != true && ext.is_none_or(|e| text(f, "ext") == e)
    })?;
    Some(vec![video.clone(), sound.clone()])
}

/// `fresh`: ask YouTube even when a recent analysis is there (its addresses were refused).
async fn direct_tracks(job: &MediaJob, proxy: Option<&str>, fresh: bool) -> Result<(crate::hls::DirectTrack, Option<crate::hls::DirectTrack>, String, String), String> {
    let mut args = args!["-J", "--no-warnings", "-f", video_selector(&job.req)];
    if !fresh {
        // The extension asks for the analysis when the quality menu opens; it may still run.
        wait_for_analysis(&job.req.url, Duration::from_secs(20)).await;
    }
    let saved = if fresh { None } else { recent_analysis(&job.req.url) };
    let picked = saved.as_ref().and_then(|path| {
        let info: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        let formats = pick_formats(&info, &video_selector(&job.req))?;
        Some((info, formats))
    });
    let (info, formats) = match picked {
        Some(p) => p,
        None => {
            let _temps = match &saved {
                // Only the format choice: no network, no cookies or proxy needed.
                Some(path) => {
                    args.extend(args!["--load-info-json", path]);
                    TempFiles(Vec::new())
                }
                None => {
                    if let Some(p) = proxy {
                        args.extend(args!["--proxy", p]);
                    }
                    common_args(&mut args, &job.req, job.req.impersonate)
                }
            };
            let (code, lines) = crate::ytdlp::output(args, Duration::from_secs(90)).await?;
            let info: Value = lines
                .iter()
                .find(|l| l.starts_with('{'))
                .filter(|_| code == 0)
                .and_then(|l| serde_json::from_str(l).ok())
                .ok_or_else(|| error_line(&lines.join("\n")))?;
            let formats = info["requested_formats"].as_array().cloned().unwrap_or_else(|| vec![info.clone()]);
            (info, formats)
        }
    };
    let mut tracks = Vec::new();
    for f in &formats {
        let url = Some(f).filter(|f| text(f, "protocol") == "https").and_then(|f| reqwest::Url::parse(text(f, "url")).ok());
        let (Some(url), Some(size)) = (url, f["filesize"].as_u64().filter(|s| *s > 0)) else {
            return Err(format!("format {} is not a plain file of known size", text(f, "format_id")));
        };
        let track = crate::hls::DirectTrack { url, size, ext: text(f, "ext").to_string(), id: text(f, "format_id").to_string() };
        tracks.push((text(f, "vcodec") == "none", track));
    }
    tracks.sort_by_key(|(audio_only, _)| *audio_only);
    let mut tracks = tracks.into_iter().map(|(_, t)| t);
    let video = tracks.next().ok_or("no format")?;
    let user_agent = formats[0]["http_headers"]["User-Agent"].as_str().unwrap_or_default().to_string();
    Ok((video, tracks.next(), user_agent, real_title(text(&info, "title")).to_string()))
}

/// YouTube like IDM: yt-dlp only finds the file addresses of the chosen quality; this
/// program downloads them in parallel ranges and joins them. None = leave it to yt-dlp.
async fn youtube_direct(job: &MediaJob, progress: &Arc<MediaProgress>, proxy: Option<&str>) -> Option<Outcome> {
    // Addresses expire after some hours: on a refusal fetch fresh ones once (kept parts stay).
    for attempt in 0..2 {
        let (video, audio, user_agent, title) = match direct_tracks(job, proxy, attempt > 0).await {
            Ok(t) => t,
            // The saved analysis did not fit: ask YouTube itself before leaving it to yt-dlp.
            Err(why) if attempt == 0 && recent_analysis(&job.req.url).is_some() => {
                save_log(job, &format!("Saved analysis not usable ({why}); analysing again"));
                continue;
            }
            Err(why) => {
                save_log(job, &format!("Own downloader skipped ({why}); using yt-dlp"));
                return None;
            }
        };
        let mut req = job.req.clone();
        if !user_agent.is_empty() {
            req.user_agent = user_agent;
        }
        // The same name yt-dlp would have given: the chosen file name, the given title, the video's.
        if let Some(stem) = job.req.file_name.as_deref().filter(|n| !n.is_empty()).and_then(|n| Path::new(n).file_stem()) {
            req.title = stem.to_string_lossy().into_owned();
        } else if req.title.trim().is_empty() {
            req.title = title;
        }
        let params = crate::hls::Params {
            client: &job.client,
            req: &req,
            cancel: &job.cancel,
            timeout: job.timeout,
            connections: job.connections,
            parts: &parts_dir(&job.parts_root, job.id, job.created_at),
            log: Some(job.log_dir.join(format!("download-{}.log", job.id))),
            rotating: proxy.is_some(),
            dir: &job.dir,
            limiter: job.limiter.clone(),
        };
        match crate::hls::run_direct(params, video, audio, YOUTUBE_CHUNK, progress).await {
            crate::hls::HlsResult::Done(outcome) => return Some(outcome),
            crate::hls::HlsResult::Fallback(reason) if attempt == 0 && reason.contains("HTTP 403") => {
                save_log(job, &format!("{reason}; fetching fresh addresses"));
            }
            crate::hls::HlsResult::Fallback(reason) => {
                save_log(job, &format!("Own downloader failed ({reason}); using yt-dlp"));
                return None;
            }
        }
    }
    None
}

async fn run_once(job: &MediaJob, progress: &Arc<MediaProgress>, container: &str, impersonate: bool, proxy: Option<&str>) -> Attempt {
    let failed = |message: String, log: String| Attempt::Failed { message, log };
    // A new run (after the own downloader or a failed merge) starts with the data again.
    progress.joining.store(false, Ordering::Relaxed);
    progress.connections.store(0, Ordering::Relaxed);
    crate::download::lock(&progress.segments).clear();
    crate::download::lock(&progress.active).clear();
    crate::download::lock(&progress.lanes).clear();
    let parts = parts_dir(&job.parts_root, job.id, job.created_at);
    // yt-dlp finishes into its own folder; the file is then moved to the download folder
    // under a free name (yt-dlp would skip a download whose name already exists there).
    let out_dir = parts.join("out");
    let _ = std::fs::create_dir_all(&out_dir);
    let template = if let Some(name) = job.req.file_name.as_deref().filter(|n| !n.is_empty()) {
        let stem = Path::new(name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| name.to_string());
        format!("{}.%(ext)s", filename::sanitize(&stem).replace('%', "%%"))
    } else if !job.req.title.trim().is_empty() {
        // A name given with the download (series downloader, "Download File Info") wins over
        // the site's own title, also for pages that yt-dlp extracts.
        format!("{}.%(ext)s", filename::sanitize(&job.req.title).replace('%', "%%"))
    } else if job.req.manifest.is_some() {
        // A copied playlist has no title of its own: the name chosen when the download was added.
        let stem = Path::new(&job.file_name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "video".into());
        format!("{}.%(ext)s", filename::sanitize(&stem).replace('%', "%%"))
    } else {
        "%(title).150B.%(ext)s".into()
    };
    // --no-quiet: --print would hide yt-dlp's normal output, which the log needs on failure.
    let mut args = args!["--newline", "--progress", "--no-simulate", "--no-quiet", "--progress-template", PROGRESS];
    args.extend(args!["--print", "before_dl:INFO|%(filesize,filesize_approx)s|%(title)s"]);
    args.extend(args!["--print", "after_move:FILE|%(filepath)s"]);
    args.extend(args!["--concurrent-fragments", "8", "--retries", "10", "--fragment-retries", "10"]);
    args.extend(args!["-P", &out_dir, "-P", format!("temp:{}", parts.display()), "-o", template]);
    let rate = job.limiter.rate();
    if rate > 0 {
        args.extend(args!["--limit-rate", rate.to_string()]);
    }
    if job.req.audio {
        args.extend(args!["-f", "ba/b", "-x", "--audio-format", "mp3", "--audio-quality", "0"]);
    } else {
        args.extend(args!["-f", video_selector(&job.req), "--merge-output-format", container]);
    }
    if let Some(p) = proxy {
        args.extend(args!["--proxy", p]);
    }
    let _temps = common_args(&mut args, &job.req, impersonate);

    let mut run = match crate::ytdlp::Run::start(args).await {
        Ok(r) => r,
        Err(e) => return failed(e, String::new()),
    };
    let mut log: VecDeque<String> = VecDeque::new();
    let mut file: Option<PathBuf> = None;
    // Bytes of files already finished in this run (video, then audio).
    let mut base = 0u64;
    let mut current_format = String::new();
    let mut last_bytes = 0u64;
    let mut code = -1;
    loop {
        let ev = tokio::select! {
            _ = job.cancel.cancelled() => {
                run.stop().await;
                return Attempt::Done(Outcome::Cancelled);
            }
            ev = run.next() => ev,
        };
        let line = match ev {
            Some(crate::ytdlp::Event::Line(l)) => l,
            Some(crate::ytdlp::Event::Exit(c)) => {
                code = c;
                break;
            }
            None => break,
        };
        if let Some(rest) = line.find("PROG|").map(|i| &line[i + 5..]) {
            let f: Vec<&str> = rest.split('|').collect();
            let n = |i: usize| f.get(i).and_then(|s| s.parse::<f64>().ok()).map(|x| x as u64);
            let fmt = f.get(3).copied().unwrap_or("").to_string();
            if fmt != current_format {
                base += last_bytes; // next file of a merged download
                last_bytes = 0;
                current_format = fmt;
            }
            if let Some(d) = n(0) {
                last_bytes = d;
                progress.downloaded.store(base + d, Ordering::Relaxed);
            }
            let file_total = n(1).or(n(2)).unwrap_or(0);
            let known = progress.total.load(Ordering::Relaxed);
            if known < base + file_total {
                progress.total.store(base + file_total, Ordering::Relaxed);
            }
            continue;
        }
        // yt-dlp joins the video and audio it downloaded (or fixes up a stream) after the data.
        if line.starts_with("[Merger]") || line.starts_with("[FixupM3u8]") {
            progress.joining.store(true, Ordering::Relaxed);
        }
        if let Some(rest) = line.strip_prefix("INFO|") {
            let (size, title) = rest.split_once('|').unwrap_or((rest, ""));
            if let Ok(s) = size.parse::<f64>() {
                progress.total.store(s as u64, Ordering::Relaxed);
            }
            let title = real_title(title);
            if !title.is_empty() && title != "NA" {
                *lock(&progress.title) = Some(title.to_string());
            }
        } else if let Some(path) = line.strip_prefix("FILE|") {
            file = Some(PathBuf::from(path));
        }
        log.push_back(line);
        if log.len() > 400 {
            log.pop_front();
        }
    }
    let log_text = log.iter().cloned().collect::<Vec<_>>().join("\n");
    match code {
        0 => {
            // The printed path may be unreadable (code page): then the finished file in the
            // job's own output folder is the one.
            let Some(path) = file.filter(|p| p.is_file()).or_else(|| newest_media_file(&out_dir)) else {
                return failed("yt-dlp finished but no file was found".into(), log_text);
            };
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let wanted = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "video.mp4".into());
            if let Err(e) = std::fs::create_dir_all(&job.dir) {
                return failed(format!("Cannot create the download folder: {e}"), log_text);
            }
            let name = filename::unique_final(&job.dir, &wanted);
            let target = job.dir.join(&name);
            // rename fails across drives; copy then
            if std::fs::rename(&path, &target).is_err() {
                if let Err(e) = std::fs::copy(&path, &target) {
                    return failed(format!("Cannot move the finished file: {e}"), log_text);
                }
            }
            filename::mark_of_the_web(&target, &job.req.url, referrer(&job.req));
            let _ = std::fs::remove_dir_all(&parts);
            if let Some(root) = parts.parent() {
                let _ = std::fs::remove_dir(root); // only if no other job is in it
            }
            progress.downloaded.store(size, Ordering::Relaxed);
            progress.total.store(size, Ordering::Relaxed);
            Attempt::Done(Outcome::Completed { file_name: name, total: size, warning: None })
        }
        _ => failed(error_line(&log_text), log_text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_selectors_pick_like_yt_dlp() {
        let info = json!({ "formats": [
            { "format_id": "139", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.5" },
            { "format_id": "140", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2" },
            { "format_id": "251", "ext": "webm", "vcodec": "none", "acodec": "opus" },
            { "format_id": "sb0", "ext": "mhtml", "vcodec": "none", "acodec": "none" },
            { "format_id": "18", "ext": "mp4", "vcodec": "avc1", "acodec": "mp4a.40.2" },
            { "format_id": "299", "ext": "mp4", "vcodec": "avc1", "acodec": "none" },
        ] });
        let ids = |s: &str| pick_formats(&info, s).map(|f| f.iter().map(|f| text(f, "format_id").to_string()).collect::<Vec<_>>());
        assert_eq!(ids("299+ba[ext=m4a]/299+ba/299").unwrap(), ["299", "140"]);
        assert_eq!(ids("299+ba/299").unwrap(), ["299", "251"]);
        assert_eq!(ids("18").unwrap(), ["18"]);
        assert_eq!(ids("18+ba/18"), None);
        assert_eq!(ids("137+ba/137"), None);
        assert_eq!(ids("bv*[height<=720]+ba/b[height<=720]/bv*+ba/b"), None);
    }

    #[test]
    fn video_codec_names() {
        assert_eq!(video_codec("avc1.640028,mp4a.40.2"), "H.264");
        assert_eq!(video_codec("mp4a.40.2,hvc1.1.6.L120.90"), "H.265");
        assert_eq!(video_codec("vp09.00.40.08"), "VP9");
        assert_eq!(video_codec("av01.0.08M.08"), "AV1");
        assert_eq!(video_codec("h264"), "H.264");
        assert_eq!(video_codec("mp4a.40.2"), "");
        assert_eq!(video_codec("none"), "");
    }

    #[test]
    fn manifest_gets_codecs_for_separate_audio() {
        let req = MediaRequest {
            url: "https://cdn.example/v/master.m3u8".into(),
            manifest: Some(
                "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",URI=\"audio/a.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"aud\"\nhi/index.m3u8\n".into(),
            ),
            ..Default::default()
        };
        let dir = std::env::temp_dir();
        let path = write_manifest_file(&dir, &req).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(text.contains("URI=\"https://cdn.example/v/audio/a.m3u8\""));
        assert!(text.contains("AUDIO=\"aud\",CODECS=\"avc1.640028\""));
        assert!(text.contains("\nhttps://cdn.example/v/hi/index.m3u8\n"));
    }

    #[test]
    fn options_pick_one_per_height() {
        let formats: Vec<Value> = serde_json::from_str(
            r#"[{"format_id":"a","vcodec":"none","acodec":"mp4a","ext":"m4a","abr":128,"filesize":1000},
                {"format_id":"v1","vcodec":"avc1","acodec":"none","ext":"mp4","height":720,"tbr":1000,"filesize":5000},
                {"format_id":"v2","vcodec":"vp9","acodec":"none","ext":"webm","height":720,"tbr":2000},
                {"format_id":"v3","vcodec":"avc1","acodec":"none","ext":"mp4","height":1080,"tbr":3000}]"#,
        )
        .unwrap();
        let o = options(&formats, Some(60.0));
        assert_eq!(o.len(), 3);
        assert_eq!(o[0]["selector"], "v3+ba[ext=m4a]/v3+ba/v3");
        assert_eq!(o[1]["selector"], "v1+ba[ext=m4a]/v1+ba/v1");
        assert_eq!(o[1]["label"], "MP4 720p H.264 (5.9 KB)");
        assert_eq!(o[2]["audio"], true);

        // YouTube: the HLS copy reports a higher (peak) bitrate; the plain file is picked.
        let formats: Vec<Value> = serde_json::from_str(
            r#"[{"format_id":"312","protocol":"m3u8_native","vcodec":"avc1","acodec":"none","ext":"mp4","height":1080,"tbr":7400},
                {"format_id":"299","protocol":"https","vcodec":"avc1","acodec":"none","ext":"mp4","height":1080,"tbr":3200,"filesize":5000}]"#,
        )
        .unwrap();
        assert_eq!(options(&formats, None)[0]["selector"], "299");
    }

    #[test]
    fn analyses_are_kept_by_video() {
        assert_eq!(analysis_key("https://www.youtube.com/watch?v=abc&t=10s&list=PL1"), "youtube:abc");
        assert_eq!(analysis_key("https://youtu.be/abc?t=3"), "youtube:abc");
        assert_eq!(analysis_key("https://www.youtube.com/shorts/abc"), "youtube:abc");
        assert_eq!(analysis_key("https://vimeo.com/1"), "https://vimeo.com/1");
    }

    #[test]
    fn youtube_hosts() {
        let req = |url: &str| MediaRequest { url: url.into(), ..Default::default() };
        assert!(is_youtube(&req("https://www.youtube.com/watch?v=x")));
        assert!(is_youtube(&req("https://youtu.be/x")));
        assert!(is_youtube(&req("https://music.youtube.com/watch?v=x")));
        assert!(!is_youtube(&req("https://notyoutube.com/watch?v=x")));
        assert!(!is_youtube(&req("https://vimeo.com/1")));
    }

    #[test]
    fn cookie_header_matches_domain() {
        let req = MediaRequest {
            url: "https://video.site.com/a.mp4".into(),
            cookies: vec![
                Cookie { domain: ".site.com".into(), name: "a".into(), value: "1".into(), ..Default::default() },
                Cookie { domain: "other.com".into(), name: "b".into(), value: "2".into(), ..Default::default() },
            ],
            ..Default::default()
        };
        assert_eq!(req.cookie_header(&req.url), "a=1");
    }
}
