//! Own HLS downloader: picks the variant (and its separate audio track), downloads the
//! segments in parallel with retries, decrypts AES-128, and joins them with ffmpeg
//! without re-encoding. Segments are kept between runs, so a paused download continues.
//! Streams it cannot handle (live, SAMPLE-AES/DRM) are left to yt-dlp.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use futures_util::{stream, TryStreamExt};
use reqwest::header::RANGE;
use reqwest::{Client, Url};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, SemaphorePermit};
use tokio_util::sync::CancellationToken;

use crate::download::Outcome;
use crate::filename;
use crate::media::{referrer, MediaProgress, MediaRequest};
use crate::tools::{self, CREATE_NO_WINDOW};

const SEGMENT_TRIES: u32 = 6;
/// Extra tries for "too many requests": the server is busy, not refusing.
const THROTTLE_TRIES: u32 = 15;
/// How long a segment may wait in all for pauses the server asks for (Retry-After).
const MAX_SERVER_WAIT: Duration = Duration::from_secs(45 * 60);
const IGNORED_RANGE: &str = "Server ignored the byte range";

pub(crate) enum HlsResult {
    Done(Outcome),
    /// Not something this downloader handles; use yt-dlp instead.
    Fallback(String),
}

/// Streams the extension found on the network (not site pages or audio extraction).
pub(crate) fn should_use(req: &MediaRequest) -> bool {
    req.kind == "media" && req.stream == "HLS" && !req.audio && !req.impersonate
}

// ---------------------------------------------------------------- playlists

/// `KEY=value,KEY="quoted, value"` attribute lists.
fn attrs(s: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut rest = s;
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else { break };
        let key = rest[..eq].trim().trim_start_matches(',').trim().to_ascii_uppercase();
        rest = &rest[eq + 1..];
        let value;
        if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').unwrap_or(r.len());
            value = r[..end].to_string();
            rest = r.get(end + 1..).unwrap_or("");
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            value = rest[..end].trim().to_string();
            rest = &rest[end..];
        }
        rest = rest.trim_start_matches(',');
        out.insert(key, value);
    }
    out
}

#[derive(Debug, Clone)]
pub(crate) struct Variant {
    pub(crate) uri: Url,
    pub(crate) bandwidth: u64,
    /// AVERAGE-BANDWIDTH (0 if missing): closer to the real size than the peak.
    pub(crate) average: u64,
    pub(crate) width: Option<u64>,
    pub(crate) height: Option<u64>,
    /// CODECS attribute as written ("avc1.640028,mp4a.40.2"), empty if missing.
    pub(crate) codecs: String,
    audio: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Rendition {
    group: String,
    pub(crate) uri: Url,
    default: bool,
}

pub(crate) fn parse_master(text: &str, base: &Url) -> (Vec<Variant>, Vec<Rendition>) {
    let mut variants = Vec::new();
    let mut audio = Vec::new();
    let mut pending: Option<HashMap<String, String>> = None;
    for line in text.lines().map(str::trim) {
        if let Some(a) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = Some(attrs(a));
        } else if let Some(a) = line.strip_prefix("#EXT-X-MEDIA:") {
            let a = attrs(a);
            if a.get("TYPE").map(String::as_str) == Some("AUDIO") {
                if let (Some(g), Some(u)) = (a.get("GROUP-ID"), a.get("URI").and_then(|u| base.join(u).ok())) {
                    audio.push(Rendition { group: g.clone(), uri: u, default: a.get("DEFAULT").map(String::as_str) == Some("YES") });
                }
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            if let (Some(a), Ok(uri)) = (pending.take(), base.join(line)) {
                let size = |i: usize| a.get("RESOLUTION").and_then(|r| r.split('x').nth(i)).and_then(|n| n.parse().ok());
                let num = |k: &str| a.get(k).and_then(|b| b.parse().ok()).unwrap_or(0);
                variants.push(Variant {
                    uri, bandwidth: num("BANDWIDTH"), average: num("AVERAGE-BANDWIDTH"),
                    width: size(0), height: size(1), codecs: a.get("CODECS").cloned().unwrap_or_default(),
                    audio: a.get("AUDIO").cloned(),
                });
            }
        }
    }
    (variants, audio)
}

/// The wanted resolution; if the stream does not offer it, the closest one below it
/// (or the smallest above); without a wish, the best.
fn pick_variant(variants: &[Variant], wanted: Option<u64>) -> &Variant {
    fn best<'a>(list: impl Iterator<Item = &'a Variant>) -> Option<&'a Variant> {
        list.max_by_key(|v| (v.height.unwrap_or(0), v.bandwidth))
    }
    let pick = match wanted {
        None => None,
        Some(h) => best(variants.iter().filter(|v| v.height == Some(h)))
            .or_else(|| best(variants.iter().filter(|v| v.height.is_some_and(|x| x < h))))
            .or_else(|| variants.iter().filter(|v| v.height.is_some()).min_by_key(|v| (v.height, std::cmp::Reverse(v.bandwidth)))),
    };
    pick.or_else(|| variants.iter().max_by_key(|v| v.bandwidth)).expect("variants is not empty")
}

#[derive(Debug, Clone, PartialEq)]
struct ByteRange {
    len: u64,
    offset: u64,
}

#[derive(Debug, Clone)]
struct Key {
    uri: Url,
    iv: Option<[u8; 16]>,
}

#[derive(Debug, Clone)]
struct Segment {
    uri: Url,
    range: Option<ByteRange>,
    key: Option<Key>,
    seq: u64,
}

#[derive(Debug)]
struct MediaPlaylist {
    init: Option<(Url, Option<ByteRange>)>,
    segments: Vec<Segment>,
    /// Has #EXT-X-ENDLIST (or is declared VOD); otherwise it may be live.
    ended: bool,
}

/// What a playlist is like, for the log when it is left to yt-dlp.
fn describe(text: &str) -> String {
    let keys: Vec<&str> = text.lines().filter(|l| l.starts_with("#EXT-X-KEY")).take(2).collect();
    let segments = text.lines().filter(|l| !l.is_empty() && !l.starts_with('#')).count();
    format!(
        "{} segments; {}; {}; {}",
        segments,
        if text.contains("#EXT-X-ENDLIST") { "has ENDLIST" } else { "no ENDLIST" },
        text.lines().find(|l| l.starts_with("#EXT-X-PLAYLIST-TYPE")).unwrap_or("no PLAYLIST-TYPE"),
        if keys.is_empty() { "not encrypted".to_string() } else { keys.join(" | ") }
    )
}

fn parse_range(s: &str, last_end: &HashMap<Url, u64>, uri: Option<&Url>) -> Option<ByteRange> {
    let (len, off) = match s.split_once('@') {
        Some((l, o)) => (l.trim().parse().ok()?, Some(o.trim().parse().ok()?)),
        None => (s.trim().parse().ok()?, None),
    };
    let offset = off.or_else(|| uri.and_then(|u| last_end.get(u).copied())).unwrap_or(0);
    Some(ByteRange { len, offset })
}

fn parse_iv(s: &str) -> Option<[u8; 16]> {
    let hex = s.trim().trim_start_matches("0x").trim_start_matches("0X");
    let n = u128::from_str_radix(hex, 16).ok()?;
    Some(n.to_be_bytes())
}

fn parse_media(text: &str, base: &Url) -> Result<MediaPlaylist, String> {
    let ended = text.contains("#EXT-X-ENDLIST") || text.contains("#EXT-X-PLAYLIST-TYPE:VOD");
    let mut seq: u64 = 0;
    let mut key: Option<Key> = None;
    let mut init = None;
    let mut range_line: Option<String> = None;
    let mut last_end: HashMap<Url, u64> = HashMap::new();
    let mut segments = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = v.trim().parse().unwrap_or(0);
        } else if let Some(a) = line.strip_prefix("#EXT-X-KEY:") {
            let a = attrs(a);
            match a.get("METHOD").map(String::as_str) {
                Some("NONE") | None => key = None,
                Some("AES-128") => {
                    if a.get("KEYFORMAT").is_some_and(|f| f != "identity") {
                        return Err("DRM-protected stream".into());
                    }
                    let uri = a.get("URI").and_then(|u| base.join(u).ok()).ok_or("key without address")?;
                    key = Some(Key { uri, iv: a.get("IV").and_then(|v| parse_iv(v)) });
                }
                Some(m) => return Err(format!("{m} encryption")),
            }
        } else if let Some(a) = line.strip_prefix("#EXT-X-MAP:") {
            let a = attrs(a);
            let uri = a.get("URI").and_then(|u| base.join(u).ok()).ok_or("init segment without address")?;
            let range = a.get("BYTERANGE").and_then(|r| parse_range(r, &last_end, Some(&uri)));
            init = Some((uri, range));
        } else if let Some(v) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            range_line = Some(v.to_string());
        } else if !line.is_empty() && !line.starts_with('#') {
            let uri = base.join(line).map_err(|_| format!("bad segment address: {line}"))?;
            let range = range_line.take().and_then(|r| parse_range(&r, &last_end, Some(&uri)));
            if let Some(r) = &range {
                last_end.insert(uri.clone(), r.offset + r.len);
            }
            segments.push(Segment { uri, range, key: key.clone(), seq });
            seq += 1;
        }
    }
    if segments.is_empty() {
        return Err("empty playlist".into());
    }
    Ok(MediaPlaylist { init, segments, ended })
}

/// A single-quality playlist, read for the quality menu without starting yt-dlp: its length,
/// its size (exact with byte ranges, else from the first segment's bitrate) and the start of
/// the stream (init segment + first segment, decrypted) for reading the resolution.
pub(crate) struct MediaSample {
    pub(crate) duration: f64,
    pub(crate) size: Option<f64>,
    pub(crate) exact: bool,
    pub(crate) bytes: Vec<u8>,
}

/// None = live, DRM or unreadable: yt-dlp decides as before.
pub(crate) async fn sample_media(client: &Client, req: &MediaRequest, text: &str, base: &Url) -> Option<MediaSample> {
    let pl = parse_media(text, base).ok()?;
    if !pl.ended {
        return None;
    }
    let lengths: Vec<f64> = text.lines().filter_map(|l| l.trim().strip_prefix("#EXTINF:")).filter_map(|v| v.split(',').next()?.trim().parse().ok()).collect();
    let duration: f64 = lengths.iter().sum();
    if duration <= 0.0 {
        return None;
    }
    let get = |url: Url, range: Option<ByteRange>| async move {
        let mut rb = client.get(url).timeout(Duration::from_secs(10));
        for (k, v) in req.http_headers() {
            rb = rb.header(k, v);
        }
        let wanted = range.as_ref().map(|r| r.len);
        if let Some(r) = range {
            rb = rb.header(RANGE, format!("bytes={}-{}", r.offset, r.offset + r.len - 1));
        }
        let resp = rb.send().await.ok()?.error_for_status().ok()?;
        if wanted.is_some_and(|len| resp.status() != reqwest::StatusCode::PARTIAL_CONTENT && resp.content_length() != Some(len)) {
            return None; // Range ignored: the whole file, not the piece
        }
        Some(resp.bytes().await.ok()?.to_vec())
    };
    let first = &pl.segments[0];
    let mut data = get(first.uri.clone(), first.range.clone()).await?;
    if let Some(k) = &first.key {
        let key = get(k.uri.clone(), None).await.filter(|k| k.len() == 16)?;
        decrypt(&mut data, &key, k.iv.unwrap_or_else(|| (first.seq as u128).to_be_bytes())).ok()?;
    }
    let mut bytes = match &pl.init {
        Some((u, r)) => get(u.clone(), r.clone()).await?,
        None => Vec::new(),
    };
    let exact = pl.segments.iter().all(|s| s.range.is_some());
    let size = if exact {
        Some(pl.segments.iter().map(|s| s.range.as_ref().map_or(0, |r| r.len)).sum::<u64>() as f64)
    } else {
        lengths.first().filter(|&&d| d > 0.0).map(|d| data.len() as f64 / d * duration)
    };
    bytes.extend_from_slice(&data);
    Some(MediaSample { duration, size, exact, bytes })
}

// ---------------------------------------------------------------- downloading

struct Ctx<'a> {
    client: &'a Client,
    req: &'a MediaRequest,
    cancel: &'a CancellationToken,
    timeout: Duration,
    keys: AsyncMutex<HashMap<Url, Vec<u8>>>,
    progress: &'a MediaProgress,
    /// Per track (video, audio): bytes and segments so far, segments in all. Tracks differ
    /// a lot in segment size, so each is estimated on its own.
    bytes: [AtomicU64; 2],
    done: [AtomicUsize; 2],
    count: [usize; 2],
    /// The server asked to wait (HTTP 429/503 with Retry-After): no request before this.
    pause_until: std::sync::Mutex<Option<tokio::time::Instant>>,
    drop_ua: std::sync::atomic::AtomicBool,
    limiter: Arc<crate::limit::Limiter>,
    /// Segment connections. On HTTP 429/503 one is given up for good (down to one),
    /// like the HTTP engine does: servers that limit requests per IP then serve the rest.
    slots: Semaphore,
    log: Option<PathBuf>,
    rotating: bool,
    open: AtomicUsize,
    /// Connections to give up as soon as one is free.
    debt: AtomicUsize,
    /// A refusal (403) is final: an expired address, not the server reacting to load.
    final_refusal: bool,
    /// Bytes of segments still arriving (shown in the progress before they are saved).
    live: AtomicU64,
    /// Exact size of all tracks when known (direct files); 0 = estimate from the segments.
    known_total: u64,
}

enum Fail {
    Cancelled,
    Error(String),
}

impl Ctx<'_> {
    fn request(&self, url: &Url) -> reqwest::RequestBuilder {
        let mut rb = self.client.get(url.clone());
        let browser_headers = !self.drop_ua.load(Ordering::Relaxed);
        if !self.req.referer.is_empty() && browser_headers {
            rb = rb.header("Referer", &self.req.referer);
        }
        if !self.req.user_agent.is_empty() && browser_headers {
            rb = rb.header("User-Agent", &self.req.user_agent);
        }
        let cookie = self.req.cookie_header(url.as_str());
        if !cookie.is_empty() {
            rb = rb.header("Cookie", cookie);
        }
        rb
    }

    /// GET with retries; the whole body.
    async fn fetch(&self, url: &Url, range: Option<&ByteRange>) -> Result<Vec<u8>, Fail> {
        self.fetch_as(url, range, false, None).await
    }

    /// A media segment: refusals may be the server reacting to load (see below).
    /// `part`: its row in the shown parts (when their sizes are known).
    async fn fetch_segment(&self, url: &Url, range: Option<&ByteRange>, part: Option<usize>) -> Result<Vec<u8>, Fail> {
        self.fetch_as(url, range, true, part).await
    }

    /// Takes the first free row of the shown connections.
    fn take_lane(&self) -> usize {
        let mut lanes = crate::download::lock(&self.progress.lanes);
        let i = lanes.iter().position(|(_, busy)| !busy).unwrap_or(lanes.len());
        if i == lanes.len() {
            lanes.push((0, true));
        }
        lanes[i].1 = true;
        i
    }

    fn lane(&self, lane: Option<usize>, f: impl FnOnce(&mut (u64, bool))) {
        if let Some(l) = crate::download::lock(&self.progress.lanes).get_mut(lane.unwrap_or(usize::MAX)) {
            f(l);
        }
    }

    /// Changes one shown part (nothing when the parts are not shown).
    fn part(&self, part: Option<usize>, f: impl FnOnce(&mut crate::types::Seg, &mut bool)) {
        let Some(i) = part else { return };
        let mut segs = crate::download::lock(&self.progress.segments);
        let mut active = crate::download::lock(&self.progress.active);
        if let (Some(s), Some(a)) = (segs.get_mut(i), active.get_mut(i)) {
            f(s, a);
        }
    }

    async fn fetch_as(&self, url: &Url, range: Option<&ByteRange>, segment: bool, part: Option<usize>) -> Result<Vec<u8>, Fail> {
        let mut last = String::new();
        let mut throttled = 0u32;
        let mut wait_next: Option<Duration> = None;
        let mut attempt = 0u32;
        let mut waited_for_server = Duration::ZERO;
        while attempt < SEGMENT_TRIES {
            if attempt > 0 || wait_next.is_some() {
                let wait = wait_next.take().unwrap_or_else(|| Duration::from_secs(1 << (attempt - 1).min(4)));
                tokio::select! {
                    _ = self.cancel.cancelled() => return Err(Fail::Cancelled),
                    _ = tokio::time::sleep(wait) => {}
                }
            }
            // A pause the server asked for applies to every connection.
            let until = *crate::download::lock(&self.pause_until);
            if let Some(until) = until.filter(|u| *u > tokio::time::Instant::now()) {
                tokio::select! {
                    _ = self.cancel.cancelled() => return Err(Fail::Cancelled),
                    _ = tokio::time::sleep_until(until) => {}
                }
            }
            let mut rb = self.request(url);
            if let Some(r) = range {
                rb = rb.header(RANGE, format!("bytes={}-{}", r.offset, r.offset + r.len - 1));
            }
            // Bytes of this try already shown in the progress (taken back when it ends).
            let shown = AtomicU64::new(0);
            let lane = segment.then(|| self.take_lane());
            if segment {
                self.progress.connections.fetch_add(1, Ordering::Relaxed);
            }
            let timed_out = || "operation timed out".to_string();
            let result = tokio::select! {
                _ = self.cancel.cancelled() => return Err(Fail::Cancelled),
                r = async {
                    let mut resp = tokio::time::timeout(self.timeout * 4, rb.send()).await.map_err(|_| timed_out())?.map_err(|e| crate::download::describe(&e))?;
                    let status = resp.status();
                    if !status.is_success() {
                        let after = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
                        return Err(match after {
                            Some(a) => format!("HTTP {} retry {a}", status.as_u16()),
                            None => format!("HTTP {}", status.as_u16()),
                        });
                    }
                    // A server that ignores Range sends the whole file: that is not the segment.
                    if range.is_some_and(|r| status != reqwest::StatusCode::PARTIAL_CONTENT && resp.content_length() != Some(r.len)) {
                        return Err(format!("{IGNORED_RANGE} (HTTP {})", status.as_u16()));
                    }
                    // Read as it comes: the speed limit applies to the network (not afterwards to
                    // the whole segment) and large segments show progress while they download.
                    // The time limit is per wait for data, so a slow limit does not cut a segment off.
                    let mut body = Vec::with_capacity(range.map_or(0, |r| r.len as usize));
                    while let Some(chunk) = tokio::time::timeout(self.timeout, resp.chunk()).await.map_err(|_| timed_out())?.map_err(|e| crate::download::describe(&e))? {
                        if !self.limiter.take(chunk.len(), self.cancel).await {
                            return Err("cancelled".to_string());
                        }
                        body.extend_from_slice(&chunk);
                        if segment {
                            shown.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                            self.live.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                            self.part(part, |s, active| {
                                s.pos = (s.pos + chunk.len() as u64).min(s.end);
                                *active = true;
                            });
                            self.lane(lane, |l| l.0 += chunk.len() as u64);
                            self.publish();
                        }
                    }
                    // A short range would be kept as a finished segment and corrupt the file.
                    match range {
                        Some(r) if body.len() as u64 != r.len => Err(format!("short range: {} of {} bytes", body.len(), r.len)),
                        _ => Ok(body),
                    }
                } => r,
            };
            if segment {
                self.progress.connections.fetch_sub(1, Ordering::Relaxed);
            }
            self.lane(lane, |l| l.1 = false);
            // A finished segment's bytes stay shown until download_all has counted it.
            let failed = result.is_err();
            if failed {
                self.live.fetch_sub(shown.load(Ordering::Relaxed), Ordering::Relaxed);
            }
            self.part(part, |s, active| {
                *active = false;
                if failed {
                    s.pos = s.start;
                }
            });
            match result {
                Ok(b) => return Ok(b),
                Err(_) if self.cancel.is_cancelled() => return Err(Fail::Cancelled),
                // A missing or forbidden segment will not appear by asking again soon.
                // Missing or refused (bot protection, expired token): asking again soon will not help.
                // A segment refused while its playlist (fetched just before) was not: often the
                // server reacting to many parallel requests. Fewer connections and a pause, like
                // for "too many requests"; still refused with a single connection = a real refusal.
                Err(e) if e == "HTTP 403" && segment && !self.final_refusal && !(self.open.load(Ordering::SeqCst) == 1 && throttled >= 3) && throttled < THROTTLE_TRIES => {
                    throttled += 1;
                    self.throttle();
                    let wait = Duration::from_secs(5 * u64::from(throttled.min(6)));
                    self.note(&format!("{e} after segments came through — slowing down, waiting {} s, connections now {}", wait.as_secs(), self.open.load(Ordering::SeqCst)));
                    wait_next = Some(wait);
                    last = e;
                    continue;
                }
                Err(e) if matches!(e.as_str(), "HTTP 401" | "HTTP 403" | "HTTP 404" | "HTTP 410") || e.starts_with(IGNORED_RANGE) => {
                    return Err(Fail::Error(format!("{e} for {url}")));
                }
                // A name that did not resolve twice will not resolve in the next half minute.
                Err(e) if dns_failure(&e) && attempt >= 1 => {
                    return Err(Fail::Error(format!("{e} for {url}")));
                }
                // Through the IP-rotation pool the refusal is for one proxy only: the next
                // request leaves through another one.
                Err(e) if (e.starts_with("HTTP 429") || e.starts_with("HTTP 503")) && self.rotating && throttled < THROTTLE_TRIES * 2 => {
                    throttled += 1;
                    self.note(&format!("{e} — trying again through another proxy"));
                    wait_next = Some(Duration::from_millis(500));
                    last = e;
                    continue;
                }
                // Too many requests in a time window, and the server says how long it lasts:
                // all connections wait that long, then go on as before (it is a quota, not a
                // limit on connections).
                Err(e) if (e.starts_with("HTTP 429") || e.starts_with("HTTP 503")) && e.contains(" retry ") && waited_for_server < MAX_SERVER_WAIT => {
                    let secs = e.rsplit(' ').next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(30).clamp(1, 900);
                    let until = tokio::time::Instant::now() + Duration::from_secs(secs);
                    let mut pause = crate::download::lock(&self.pause_until);
                    if pause.is_none_or(|p| p < until) {
                        *pause = Some(until);
                        drop(pause);
                        self.note(&format!("{e} — the server asks to wait {secs} s; all connections pause"));
                    }
                    waited_for_server += Duration::from_secs(secs);
                    self.progress.server_wait.fetch_max(secs, Ordering::Relaxed);
                    last = e;
                    continue;
                }
                // Too many requests / busy without a time: fewer connections, wait, go on.
                Err(e) if (e.starts_with("HTTP 429") || e.starts_with("HTTP 503")) && throttled < THROTTLE_TRIES => {
                    throttled += 1;
                    self.throttle();
                    let asked = e.rsplit(' ').next().and_then(|n| n.parse::<u64>().ok()).filter(|_| e.contains("retry"));
                    let wait = Duration::from_secs(asked.unwrap_or(2u64 << throttled.min(4)).clamp(1, 60));
                    self.note(&format!("{e} — waiting {} s, connections now {}", wait.as_secs(), self.open.load(Ordering::SeqCst)));
                    wait_next = Some(wait);
                    last = e;
                    continue;
                }
                // Cut off before any answer: try without the browser's User-Agent (see download.rs).
                Err(e) if !e.starts_with("HTTP ") && !(self.req.user_agent.is_empty() && self.req.referer.is_empty()) && !self.drop_ua.swap(true, Ordering::Relaxed) => {
                    last = e;
                }
                Err(e) => {
                    self.note(&format!("try {} failed: {e} — {}", attempt + 1, url.path()));
                    last = e;
                }
            }
            attempt += 1;
        }
        Err(Fail::Error(format!("{last} for {url}")))
    }

    async fn key(&self, uri: &Url) -> Result<Vec<u8>, Fail> {
        let mut keys = self.keys.lock().await;
        if let Some(k) = keys.get(uri) {
            return Ok(k.clone());
        }
        let k = self.fetch(uri, None).await?;
        if k.len() != 16 {
            return Err(Fail::Error("invalid AES-128 key".into()));
        }
        keys.insert(uri.clone(), k.clone());
        Ok(k)
    }

    /// One line in the download's log (rare events only: retries, slow-downs).
    fn note(&self, line: &str) {
        use std::io::Write;
        let Some(path) = &self.log else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let _ = writeln!(f, "[{}] {line}", secs % 86400);
        }
    }

    async fn slot(&self) -> Result<SemaphorePermit<'_>, Fail> {
        tokio::select! {
            _ = self.cancel.cancelled() => Err(Fail::Cancelled),
            p = self.slots.acquire() => p.map_err(|_| Fail::Cancelled),
        }
    }

    fn release(&self, permit: SemaphorePermit<'_>) {
        if self.debt.try_update(Ordering::SeqCst, Ordering::SeqCst, |d| d.checked_sub(1)).is_ok() {
            permit.forget();
        }
    }

    /// One connection less (never below one).
    fn throttle(&self) {
        if self.open.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| (n > 1).then(|| n - 1)).is_ok() {
            self.debt.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A segment is saved: `added` bytes on disk, `fetched` of them were shown while arriving.
    fn report(&self, track: usize, added: u64, fetched: u64) {
        self.bytes[track].fetch_add(added, Ordering::Relaxed);
        self.done[track].fetch_add(1, Ordering::Relaxed);
        self.live.fetch_sub(fetched, Ordering::Relaxed);
        self.publish();
    }

    fn publish(&self) {
        let mut downloaded = self.live.load(Ordering::Relaxed);
        let mut total = 0;
        for t in 0..2 {
            let (bytes, done) = (self.bytes[t].load(Ordering::Relaxed), self.done[t].load(Ordering::Relaxed) as u64);
            downloaded += bytes;
            // Total from the average segment size so far (of this track).
            if done > 0 {
                total += bytes / done * self.count[t] as u64;
            }
        }
        if self.known_total > 0 {
            total = self.known_total;
        }
        self.progress.downloaded.store(downloaded, Ordering::Relaxed);
        self.progress.total.store(total.max(downloaded), Ordering::Relaxed);
    }
}

fn decrypt(data: &mut Vec<u8>, key: &[u8], iv: [u8; 16]) -> Result<(), Fail> {
    type Dec = cbc::Decryptor<aes::Aes128>;
    let len = Dec::new(key.into(), &iv.into())
        .decrypt_padded_mut::<Pkcs7>(data)
        .map_err(|_| Fail::Error("decryption failed (wrong key?)".into()))?
        .len();
    data.truncate(len);
    Ok(())
}

/// Downloads all segments of a playlist into `dir` as 00000.seg, 00001.seg, ...
/// (existing files from an earlier run are kept) and returns them in order.
/// `first_part`: the row of its first segment in the shown parts.
async fn download_all(ctx: &Ctx<'_>, track: usize, pl: &MediaPlaylist, dir: &Path, connections: usize, first_part: usize) -> Result<Vec<PathBuf>, Fail> {
    std::fs::create_dir_all(dir).map_err(|e| Fail::Error(e.to_string()))?;
    let mut files = Vec::new();
    if let Some((uri, range)) = &pl.init {
        let path = dir.join("init.seg");
        if !path.is_file() {
            let data = ctx.fetch(uri, range.as_ref()).await?;
            write_atomic(&path, &data)?;
        }
        files.push(path);
    }
    let jobs: Vec<(usize, &Segment, PathBuf)> =
        pl.segments.iter().enumerate().map(|(i, s)| (i, s, dir.join(format!("{i:05}.seg")))).collect();
    files.extend(jobs.iter().map(|(_, _, p)| p.clone()));
    stream::iter(jobs.into_iter().map(Ok::<_, Fail>))
        .try_for_each_concurrent(connections.max(1), |(i, seg, path)| async move {
            let part = Some(first_part + i);
            if let Ok(meta) = std::fs::metadata(&path) {
                ctx.part(part, |s, _| s.pos = s.end);
                ctx.report(track, meta.len(), 0);
                return Ok(());
            }
            let permit = ctx.slot().await?;
            let fetched = ctx.fetch_segment(&seg.uri, seg.range.as_ref(), part).await;
            ctx.release(permit);
            let mut data = fetched?;
            let fetched_len = data.len() as u64;
            if let Some(k) = &seg.key {
                let key = ctx.key(&k.uri).await?;
                let iv = k.iv.unwrap_or_else(|| (seg.seq as u128).to_be_bytes());
                decrypt(&mut data, &key, iv)?;
            }
            write_atomic(&path, &data)?;
            ctx.report(track, data.len() as u64, fetched_len);
            Ok(())
        })
        .await?;
    Ok(files)
}

/// Downloads the byte ranges of one file (`ranged`) straight to their places in `file`: no
/// file per range and nothing to join. `done` holds one byte per range, 1 = saved (written
/// after its data), so a paused download continues.
async fn download_in_place(ctx: &Ctx<'_>, track: usize, pl: &MediaPlaylist, file: &Path, done: &Path, connections: usize, first_part: usize) -> Result<(), Fail> {
    let err = |e: std::io::Error| Fail::Error(format!("Cannot write to disk: {e}"));
    let size: u64 = pl.segments.iter().filter_map(|s| s.range.as_ref()).map(|r| r.len).sum();
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(err)?;
    }
    // Marks without their file (or with another one) mean nothing.
    let kept = std::fs::metadata(file).is_ok_and(|m| m.len() == size);
    let mut saved = if kept { std::fs::read(done).unwrap_or_default() } else { Vec::new() };
    saved.resize(pl.segments.len(), 0);
    std::fs::write(done, &saved).map_err(err)?;
    let open = |path: &Path| std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(path).map_err(err);
    let (data_file, done_file) = (open(file)?, open(done)?);
    if !kept {
        crate::download::make_sparse(&data_file);
        data_file.set_len(size).map_err(err)?;
    }
    let (data_file, done_file) = (&data_file, &done_file);
    stream::iter(pl.segments.iter().zip(saved).enumerate().map(Ok::<_, Fail>))
        .try_for_each_concurrent(connections.max(1), |(i, (seg, saved))| async move {
            let part = Some(first_part + i);
            let Some(range) = &seg.range else { return Err(Fail::Error("no byte range".into())) };
            if saved == 1 {
                ctx.part(part, |s, _| s.pos = s.end);
                ctx.report(track, range.len, 0);
                return Ok(());
            }
            let permit = ctx.slot().await?;
            let fetched = ctx.fetch_segment(&seg.uri, Some(range), part).await;
            ctx.release(permit);
            let data = fetched?;
            crate::download::write_all_at(data_file, &data, range.offset)
                .and_then(|_| crate::download::write_all_at(done_file, &[1], i as u64))
                .map_err(err)?;
            ctx.report(track, range.len, range.len);
            Ok(())
        })
        .await
}

/// Downloads one track into `dir` and returns its file(s), in order.
async fn download_track(ctx: &Ctx<'_>, index: usize, track: &Track, dir: &Path, connections: usize, first_part: usize) -> Result<Vec<PathBuf>, Fail> {
    if !track.in_place {
        return download_all(ctx, index, &track.pl, dir, connections, first_part).await;
    }
    let file = dir.join(format!("track.{}", track.ext));
    download_in_place(ctx, index, &track.pl, &file, &dir.join("done"), connections, first_part).await?;
    Ok(vec![file])
}

/// One file of the track's segments: `out`, or the file that is already whole.
async fn joined(track: &Track, mut files: Vec<PathBuf>, out: PathBuf, cancel: &CancellationToken) -> Result<PathBuf, Fail> {
    if track.in_place {
        return Ok(files.remove(0));
    }
    let cancel = cancel.clone();
    blocking(move || {
        concat(&files, &out, &cancel)?;
        Ok(out)
    })
    .await
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<(), Fail> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, path)).map_err(|e| Fail::Error(format!("Cannot write to disk: {e}")))
}

const COPY_CHUNK: usize = 1 << 20;

/// Copies in steps so a cancel is noticed within one step (std::io::copy cannot be stopped).
fn copy_chunks(r: &mut impl std::io::Read, w: &mut impl std::io::Write, buf: &mut [u8], cancel: &CancellationToken, err: impl Fn(std::io::Error) -> Fail) -> Result<(), Fail> {
    loop {
        if cancel.is_cancelled() {
            return Err(Fail::Cancelled);
        }
        let n = match r.read(buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(err(e)),
        };
        w.write_all(&buf[..n]).map_err(&err)?;
    }
}

/// Joins `files` into `out`; on failure or cancel no partial `out` is left. Blocking.
fn concat(files: &[PathBuf], out: &Path, cancel: &CancellationToken) -> Result<(), Fail> {
    let err = |e: std::io::Error| Fail::Error(format!("Cannot write to disk: {e}"));
    let result = (|| {
        let mut w = std::fs::File::create(out).map_err(err)?;
        let mut buf = vec![0; COPY_CHUNK];
        for f in files {
            let mut r = std::fs::File::open(f).map_err(err)?;
            copy_chunks(&mut r, &mut w, &mut buf, cancel, err)?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(out);
    }
    result
}

/// Copies across volumes (where rename fails); on failure or cancel no partial `to` is left. Blocking.
fn copy_file(from: &Path, to: &Path, cancel: &CancellationToken) -> Result<(), Fail> {
    let err = |e: std::io::Error| Fail::Error(format!("Cannot move the finished file: {e}"));
    let result = (|| {
        let mut r = std::fs::File::open(from).map_err(err)?;
        let mut w = std::fs::File::create(to).map_err(err)?;
        copy_chunks(&mut r, &mut w, &mut vec![0; COPY_CHUNK], cancel, err)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(to);
    }
    result
}

/// Runs disk work off the async threads. A panic stays a panic; a runtime shutting down counts as a cancel.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, Fail> + Send + 'static) -> Result<T, Fail> {
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(_) => Err(Fail::Cancelled),
    }
}

/// Joins video (and audio) into `out` without re-encoding.
async fn mux(video: &Path, audio: Option<&Path>, out: &Path) -> Result<(), String> {
    let ffmpeg = tools::ffmpeg().ok_or("ffmpeg was not found")?;
    let mut cmd = tokio::process::Command::new(ffmpeg);
    cmd.args(["-y", "-loglevel", "error", "-i"]).arg(video);
    if let Some(a) = audio {
        cmd.arg("-i").arg(a).args(["-map", "0:v:0", "-map", "1:a:0"]);
    }
    cmd.args(["-c", "copy", "-movflags", "+faststart"]).arg(out).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let o = cmd.output().await.map_err(|e| e.to_string())?;
    if o.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("ffmpeg failed").to_string())
    }
}

/// Parses a media playlist. One without an end marker is read again after a few seconds:
/// a live playlist moves on, a finished video that only lacks the marker stays the same.
async fn settled(ctx: &Ctx<'_>, url: &Url, text: &str) -> Result<MediaPlaylist, Step> {
    let fallback = |why: String| Step::Fallback(format!("{why} ({}) — {url}", describe(text)));
    let pl = parse_media(text, url).map_err(fallback)?;
    if pl.ended {
        return Ok(pl);
    }
    tokio::select! {
        _ = ctx.cancel.cancelled() => return Err(Step::Fail(Fail::Cancelled)),
        _ = tokio::time::sleep(Duration::from_secs(6)) => {}
    }
    let again = playlist_text(ctx, url).await.map_err(|_| fallback("playlist could not be read again".into()))?;
    let later = parse_media(&again, url).map_err(fallback)?;
    let same = later.segments.len() == pl.segments.len()
        && later.segments.iter().zip(&pl.segments).all(|(a, b)| a.uri == b.uri && a.range == b.range);
    if same { Ok(pl) } else { Err(fallback("live stream".into())) }
}

async fn playlist_text(ctx: &Ctx<'_>, url: &Url) -> Result<String, Fail> {
    let b = ctx.fetch(url, None).await?;
    Ok(String::from_utf8_lossy(&b).into_owned())
}

pub(crate) struct Params<'a> {
    pub client: &'a Client,
    pub req: &'a MediaRequest,
    pub cancel: &'a CancellationToken,
    pub timeout: Duration,
    pub connections: usize,
    pub parts: &'a Path,
    /// The download's log: retries and slow-downs are noted there.
    pub log: Option<PathBuf>,
    /// Requests leave through the IP-rotation pool: a refusal is for one proxy's IP only.
    pub rotating: bool,
    pub dir: &'a Path,
    pub limiter: Arc<crate::limit::Limiter>,
}

pub(crate) async fn run(p: Params<'_>, progress: &Arc<MediaProgress>) -> HlsResult {
    result(run_inner(&p, progress).await)
}

/// A file of known size (YouTube's separate video and audio files).
pub(crate) struct DirectTrack {
    pub url: Url,
    pub size: u64,
    pub ext: String,
    /// Tells this file from another quality of the same video (kept parts must match it).
    pub id: String,
}

/// The file fetched in byte ranges of `chunk`, like a playlist of BYTERANGE segments:
/// YouTube slows down one long request, but serves many short ones in parallel at full speed.
fn ranged(url: &Url, size: u64, chunk: u64) -> MediaPlaylist {
    let segments = (0..size.div_ceil(chunk))
        .map(|i| {
            let offset = i * chunk;
            Segment { uri: url.clone(), range: Some(ByteRange { len: chunk.min(size - offset), offset }), key: None, seq: i }
        })
        .collect();
    MediaPlaylist { init: None, segments, ended: true }
}

/// Downloads direct file addresses (found by yt-dlp) with this downloader's parallel
/// segments, resume and joining. A refusal fails at once: the address has expired.
pub(crate) async fn run_direct(p: Params<'_>, video: DirectTrack, audio: Option<DirectTrack>, chunk: u64, progress: &Arc<MediaProgress>) -> HlsResult {
    let track = |t: &DirectTrack| Track { pl: ranged(&t.url, t.size, chunk), variant: format!("{} {} one file {chunk}", t.id, t.size), ext: t.ext.clone(), in_place: true };
    let (v, a) = (track(&video), audio.as_ref().map(track));
    let mut ctx = new_ctx(&p, progress);
    ctx.final_refusal = true;
    ctx.known_total = video.size + audio.as_ref().map_or(0, |a| a.size);
    result(finish(&p, &mut ctx, v, a, progress).await)
}

fn result(r: Result<Outcome, Step>) -> HlsResult {
    match r {
        Ok(o) => HlsResult::Done(o),
        // The server's name does not resolve: yt-dlp fails the same way, so report it at once
        // (the queue then asks for a fresh address or tries again later).
        Err(Step::Fallback(e) | Step::Fail(Fail::Error(e))) if dns_failure(&e) => HlsResult::Done(Outcome::Failed(e)),
        Err(Step::Fallback(r)) => HlsResult::Fallback(r),
        Err(Step::Fail(Fail::Cancelled)) => HlsResult::Done(Outcome::Cancelled),
        // A server error or refusal (e.g. Cloudflare's 403 to a non-browser client): yt-dlp can
        // look like a real browser and use the browser's cookies. Disk errors are reported as they are.
        // Still too many requests after a long slow-down: yt-dlp would be refused the same
        // way; the download fails and is tried again later.
        Err(Step::Fail(Fail::Error(e))) if e.starts_with("HTTP 429") || e.starts_with("HTTP 503") => {
            HlsResult::Done(Outcome::Failed(format!("The server refuses more requests for now ({e})")))
        }
        Err(Step::Fail(Fail::Error(e))) if !e.starts_with("Cannot ") => HlsResult::Fallback(e),
        Err(Step::Fail(Fail::Error(e))) => HlsResult::Done(Outcome::Failed(e)),
    }
}

fn dns_failure(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    ["dns error", "no such host", "failed to lookup address", "name or service not known"].iter().any(|k| m.contains(k))
}

enum Step {
    Fallback(String),
    Fail(Fail),
}

impl From<Fail> for Step {
    fn from(f: Fail) -> Self {
        Step::Fail(f)
    }
}

fn new_ctx<'a>(p: &Params<'a>, progress: &'a MediaProgress) -> Ctx<'a> {
    Ctx {
        client: p.client,
        req: p.req,
        cancel: p.cancel,
        timeout: p.timeout,
        keys: AsyncMutex::new(HashMap::new()),
        progress,
        bytes: Default::default(),
        done: Default::default(),
        count: [0, 0],
        pause_until: Default::default(),
        drop_ua: Default::default(),
        limiter: p.limiter.clone(),
        slots: Semaphore::new(p.connections.max(1)),
        log: p.log.clone(),
        rotating: p.rotating,
        open: AtomicUsize::new(p.connections.max(1)),
        debt: AtomicUsize::new(0),
        final_refusal: false,
        live: AtomicU64::new(0),
        known_total: 0,
    }
}

/// One track to download: its segments, what identifies them, the joined file's extension.
struct Track {
    pl: MediaPlaylist,
    variant: String,
    ext: String,
    /// Byte ranges of one file, written straight to their places in it.
    in_place: bool,
}

async fn run_inner(p: &Params<'_>, progress: &Arc<MediaProgress>) -> Result<Outcome, Step> {
    let base = Url::parse(p.req.manifest_url.as_deref().unwrap_or(&p.req.url)).map_err(|_| Step::Fallback("bad address".into()))?;
    let mut ctx = new_ctx(p, progress);
    // The player's copy first: master playlist URLs often work only once.
    let top = match p.req.manifest.clone().filter(|t| t.contains("#EXTM3U")) {
        Some(t) => t,
        None => playlist_text(&ctx, &base).await.map_err(|e| match e {
            Fail::Error(e) => Step::Fallback(e),
            c => Step::Fail(c),
        })?,
    };
    let (variants, audios) = parse_master(&top, &base);
    let (video_url, video_text, audio_url, variant) = if variants.is_empty() {
        (base.clone(), top, None, String::new())
    } else {
        let pick = pick_variant(&variants, p.req.height).clone();
        let audio = pick.audio.as_ref().and_then(|g| {
            let group: Vec<&Rendition> = audios.iter().filter(|a| &a.group == g).collect();
            group.iter().find(|a| a.default).or(group.first()).map(|a| a.uri.clone())
        });
        let text = playlist_text(&ctx, &pick.uri).await?;
        let variant = format!("{}x{} {}", pick.width.unwrap_or(0), pick.height.unwrap_or(0), pick.bandwidth);
        (pick.uri, text, audio, variant)
    };
    let video = settled(&ctx, &video_url, &video_text).await?;
    let audio = match &audio_url {
        Some(u) => {
            let t = playlist_text(&ctx, u).await?;
            Some(settled(&ctx, u, &t).await?)
        }
        None => None,
    };
    // fMP4 segments (with an init segment) join into an .mp4, MPEG-TS into a .ts.
    let ext = |pl: &MediaPlaylist| if pl.init.is_some() { "mp4" } else { "ts" }.to_string();
    let video = Track { ext: ext(&video), pl: video, variant, in_place: false };
    let audio = audio.map(|a| Track { ext: ext(&a), pl: a, variant: String::new(), in_place: false });
    finish(p, &mut ctx, video, audio, progress).await
}

/// Downloads the tracks' segments, joins them and moves the result to the download folder.
async fn finish(p: &Params<'_>, ctx: &mut Ctx<'_>, video: Track, audio: Option<Track>, progress: &Arc<MediaProgress>) -> Result<Outcome, Step> {
    ctx.count = [video.pl.segments.len(), audio.as_ref().map_or(0, |a| a.pl.segments.len())];
    if let Some(t) = (!p.req.title.is_empty()).then(|| p.req.title.clone()) {
        *crate::download::lock(&progress.title) = Some(t);
    }
    let ctx = &*ctx;
    crate::download::lock(&progress.lanes).clear();

    // Segments kept from an earlier run belong to the same playlist only if the count matches
    // (after the link was refreshed the server may cut the video differently) and, for the
    // video, the same variant was picked (segment addresses change with the link, so they
    // cannot tell; another bitrate's segments or init segment would corrupt the file).
    for (name, track) in [("v", Some(&video)), ("a", audio.as_ref())] {
        let Some(Track { pl, variant, .. }) = track else { continue };
        let dir = p.parts.join(name);
        let mark = p.parts.join(format!("{name}.count"));
        let count = pl.segments.len().to_string();
        let expected = if variant.is_empty() { count.clone() } else { format!("{count} {variant}") };
        let old = std::fs::read_to_string(&mark).ok();
        // Marks written before the variant was recorded hold only the count.
        if old.as_deref() != Some(expected.as_str()) && old.as_deref() != Some(count.as_str()) {
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::create_dir_all(p.parts);
            let _ = std::fs::write(&mark, &expected);
        }
    }
    // Parts of known size (byte ranges) are shown in "Show details", video then audio.
    let ranges: Option<Vec<u64>> =
        [Some(&video), audio.as_ref()].into_iter().flatten().flat_map(|t| &t.pl.segments).map(|s| s.range.as_ref().map(|r| r.len)).collect();
    if let Some(lens) = ranges {
        let mut start = 0;
        let segs: Vec<crate::types::Seg> = lens
            .iter()
            .map(|len| {
                let s = crate::types::Seg { start, end: start + len, pos: start };
                start += len;
                s
            })
            .collect();
        *crate::download::lock(&progress.active) = vec![false; segs.len()];
        *crate::download::lock(&progress.segments) = segs;
    }
    let vfiles = download_track(ctx, 0, &video, &p.parts.join("v"), p.connections, 0).await?;
    let afiles = match &audio {
        Some(a) => Some(download_track(ctx, 1, a, &p.parts.join("a"), p.connections, video.pl.segments.len()).await?),
        None => None,
    };

    // All data is in: show "joining" instead of a falling speed while the file is put together.
    progress.joining.store(true, Ordering::Relaxed);
    progress.connections.store(0, Ordering::Relaxed);
    let vjoined = joined(&video, vfiles, p.parts.join(format!("video.{}", video.ext)), p.cancel).await?;
    let ajoined = match (&audio, afiles) {
        (Some(a), Some(files)) => Some(joined(a, files, p.parts.join(format!("audio.{}", a.ext)), p.cancel).await?),
        _ => None,
    };

    let base_name = if p.req.title.trim().is_empty() { filename::from_url(p.req.page_url.as_str()) } else { p.req.title.clone() };
    let stem = filename::sanitize(&base_name);
    let stem = if stem.is_empty() { "video".to_string() } else { stem };
    let mut produced = p.parts.join("out.mp4");
    if let Err(first) = mux(&vjoined, ajoined.as_deref(), &produced).await {
        // A codec MP4 cannot hold: try Matroska; without ffmpeg keep the joined stream.
        produced = p.parts.join("out.mkv");
        if mux(&vjoined, ajoined.as_deref(), &produced).await.is_err() {
            if ajoined.is_some() {
                return Err(Step::Fail(Fail::Error(format!("Joining video and audio failed: {first}"))));
            }
            produced = vjoined.clone();
        }
    }
    let ext = produced.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_else(|| "mp4".into());
    std::fs::create_dir_all(p.dir).map_err(|e| Fail::Error(format!("Cannot create the download folder: {e}")))?;
    let name = filename::unique_final(p.dir, &format!("{stem}.{ext}"));
    let target = p.dir.join(&name);
    let target = if std::fs::rename(&produced, &target).is_ok() {
        target
    } else {
        let cancel = p.cancel.clone();
        blocking(move || {
            copy_file(&produced, &target, &cancel)?;
            Ok(target)
        })
        .await?
    };
    filename::mark_of_the_web(&target, p.req.manifest_url.as_deref().unwrap_or(&p.req.url), referrer(p.req));
    let size = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    let _ = std::fs::remove_dir_all(p.parts);
    if let Some(root) = p.parts.parent() {
        let _ = std::fs::remove_dir(root); // only if no other job is in it
    }
    progress.downloaded.store(size, Ordering::Relaxed);
    progress.total.store(size, Ordering::Relaxed);
    Ok(Outcome::Completed { file_name: name, total: size, warning: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_with_audio_group() {
        let base = Url::parse("https://cdn.example/v/master.m3u8").unwrap();
        let text = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en, main\",DEFAULT=YES,URI=\"a/en.m3u8\"\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,AUDIO=\"aud\"\nlow/index.m3u8\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1920x1080,CODECS=\"avc1.640028,mp4a.40.2\",AUDIO=\"aud\"\nhi/index.m3u8\n";
        let (v, a) = parse_master(text, &base);
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].height, Some(1080));
        assert_eq!(v[1].uri.as_str(), "https://cdn.example/v/hi/index.m3u8");
        assert_eq!(a[0].uri.as_str(), "https://cdn.example/v/a/en.m3u8");
        assert!(a[0].default);
        assert_eq!(pick_variant(&v, Some(720)).height, Some(360)); // closest below
        assert_eq!(pick_variant(&v, Some(240)).height, Some(360)); // nothing below: smallest
        assert_eq!(pick_variant(&v, None).height, Some(1080));
    }

    #[test]
    fn media_with_key_map_and_ranges() {
        let base = Url::parse("https://cdn.example/v/index.m3u8").unwrap();
        let text = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-MAP:URI=\"init.mp4\"\n\
                    #EXT-X-KEY:METHOD=AES-128,URI=\"k.bin\",IV=0x00000000000000000000000000000001\n\
                    #EXTINF:4,\n#EXT-X-BYTERANGE:100@0\nall.m4s\n#EXTINF:4,\n#EXT-X-BYTERANGE:50\nall.m4s\n#EXT-X-ENDLIST\n";
        let pl = parse_media(text, &base).unwrap();
        assert_eq!(pl.segments.len(), 2);
        assert_eq!(pl.segments[1].range, Some(ByteRange { len: 50, offset: 100 }));
        assert_eq!(pl.segments[1].seq, 8);
        assert_eq!(pl.segments[0].key.as_ref().unwrap().iv.unwrap()[15], 1);
        assert!(pl.init.is_some());
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hls-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn concat_joins_in_order_and_keeps_sources() {
        let dir = temp_dir("concat");
        let files: Vec<PathBuf> = (0..3).map(|i| dir.join(format!("{i:05}.seg"))).collect();
        let big = vec![7u8; COPY_CHUNK + 5]; // spans more than one chunk
        std::fs::write(&files[0], b"ab").unwrap();
        std::fs::write(&files[1], &big).unwrap();
        std::fs::write(&files[2], b"cd").unwrap();
        let out = dir.join("video.ts");
        assert!(concat(&files, &out, &CancellationToken::new()).is_ok());
        let joined = std::fs::read(&out).unwrap();
        assert_eq!(joined.len(), 4 + big.len());
        assert_eq!((&joined[..2], &joined[joined.len() - 2..]), (&b"ab"[..], &b"cd"[..]));
        assert!(files.iter().all(|f| f.is_file()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_concat_and_copy_leave_no_partial_output() {
        let dir = temp_dir("cancel");
        let seg = dir.join("00000.seg");
        std::fs::write(&seg, b"data").unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let out = dir.join("video.ts");
        assert!(matches!(concat(std::slice::from_ref(&seg), &out, &cancel), Err(Fail::Cancelled)));
        assert!(!out.exists());
        let target = dir.join("final.mp4");
        assert!(matches!(copy_file(&seg, &target, &cancel), Err(Fail::Cancelled)));
        assert!(!target.exists());
        assert!(seg.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_concat_removes_partial_output() {
        let dir = temp_dir("fail");
        let seg = dir.join("00000.seg");
        std::fs::write(&seg, b"data").unwrap();
        let out = dir.join("video.ts");
        let r = concat(&[seg, dir.join("missing.seg")], &out, &CancellationToken::new());
        assert!(matches!(r, Err(Fail::Error(e)) if e.starts_with("Cannot write to disk")));
        assert!(!out.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Serves `data` in byte ranges (one request per connection) and counts the requests.
    fn range_server(data: Arc<Vec<u8>>, delay: Duration) -> (Url, Arc<AtomicUsize>) {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/f", listener.local_addr().unwrap())).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let requests = count.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let (mut conn, data, requests) = (conn.unwrap(), data.clone(), requests.clone());
                std::thread::spawn(move || {
                    let lines = std::io::BufReader::new(conn.try_clone().unwrap()).lines();
                    let head: Vec<String> = lines.map_while(Result::ok).take_while(|l| !l.is_empty()).collect();
                    let range = head.iter().find_map(|l| l.to_ascii_lowercase().strip_prefix("range: bytes=").map(str::to_string)).unwrap();
                    let (from, to) = range.split_once('-').unwrap();
                    let (from, to): (usize, usize) = (from.parse().unwrap(), to.parse().unwrap());
                    requests.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(delay);
                    let _ = write!(conn, "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{to}/{}\r\nConnection: close\r\n\r\n", to - from + 1, data.len());
                    let _ = conn.write_all(&data[from..=to]);
                });
            }
        });
        (url, count)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ranges_go_into_one_file_and_continue_after_a_pause() {
        let dir = temp_dir("inplace");
        let data: Arc<Vec<u8>> = Arc::new((0..100_003u32).map(|i| (i * 7 % 251) as u8).collect());
        let (url, requests) = range_server(data.clone(), Duration::from_millis(60));
        let pl = ranged(&url, data.len() as u64, 5_000); // 21 ranges, the last one short
        let (file, done) = (dir.join("v").join("track.mp4"), dir.join("v").join("done"));
        let (client, req) = (Client::new(), MediaRequest::default());
        let run = |cancel: CancellationToken| {
            let (client, req, dir, pl, file, done) = (&client, &req, &dir, &pl, &file, &done);
            async move {
                let progress = MediaProgress::default();
                let p = Params { client, req, cancel: &cancel, timeout: Duration::from_secs(5), connections: 3, parts: dir, log: None, rotating: false, dir, limiter: Default::default() };
                let r = download_in_place(&new_ctx(&p, &progress), 0, pl, file, done, 3, 0).await;
                (r, progress.downloaded.load(Ordering::Relaxed))
            }
        };
        let marks = || std::fs::read(&done).unwrap().iter().filter(|b| **b == 1).count();

        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(280)).await;
            stop.cancel();
        });
        assert!(matches!(run(cancel).await.0, Err(Fail::Cancelled)));
        let saved = marks();
        assert!(saved > 0 && saved < 21, "{saved}");

        requests.store(0, Ordering::SeqCst);
        let (r, downloaded) = run(CancellationToken::new()).await;
        assert!(r.is_ok());
        assert_eq!(requests.load(Ordering::SeqCst), 21 - saved, "saved ranges were fetched again");
        assert_eq!(downloaded, data.len() as u64);
        assert!(std::fs::read(&file).unwrap() == *data, "the file differs");
        assert_eq!(std::fs::read_dir(dir.join("v")).unwrap().count(), 2);

        // Without the file its marks do not count.
        std::fs::remove_file(&file).unwrap();
        requests.store(0, Ordering::SeqCst);
        assert!(run(CancellationToken::new()).await.0.is_ok());
        assert_eq!(requests.load(Ordering::SeqCst), 21);
        assert!(std::fs::read(&file).unwrap() == *data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ranged_covers_the_file_exactly() {
        let url = Url::parse("https://rr1.googlevideo.com/videoplayback?id=1").unwrap();
        let pl = ranged(&url, 25, 10);
        let ranges: Vec<_> = pl.segments.iter().map(|s| s.range.clone().unwrap()).collect();
        assert_eq!(ranges, vec![ByteRange { len: 10, offset: 0 }, ByteRange { len: 10, offset: 10 }, ByteRange { len: 5, offset: 20 }]);
        assert_eq!(ranged(&url, 20, 10).segments.len(), 2);
        assert!(pl.ended && pl.init.is_none());
    }

    #[test]
    fn live_and_drm_are_left_to_ytdlp() {
        let base = Url::parse("https://cdn.example/x.m3u8").unwrap();
        assert!(!parse_media("#EXTM3U\n#EXTINF:4,\na.ts\n", &base).unwrap().ended);
        let drm = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\"\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n";
        assert!(parse_media(drm, &base).is_err());
    }
}
