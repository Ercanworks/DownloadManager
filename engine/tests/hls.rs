//! Own HLS downloader against streams made by ffmpeg and served locally
//! (skipped when ffmpeg is not installed).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine::{DownloadInfo, Manager, MediaRequest, State};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn have(tool: &str) -> bool {
    Command::new(tool).arg("-version").output().is_ok_and(|o| o.status.success())
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("downloadmanager-hls-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ffmpeg(dir: &Path, args: &[&str]) {
    let out = Command::new("ffmpeg").current_dir(dir).args(["-hide_banner", "-loglevel", "error", "-y"]).args(args).output().unwrap();
    assert!(out.status.success(), "ffmpeg: {}", String::from_utf8_lossy(&out.stderr));
}

const SOURCE: [&str; 10] = [
    "-f", "lavfi", "-i", "testsrc=size=320x240:rate=25", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100", "-t", "6",
];

/// Two video variants with a separate, AES-128 encrypted audio playlist.
fn make_encrypted(dir: &Path) {
    std::fs::write(dir.join("enc.key"), [7u8; 16]).unwrap();
    std::fs::write(dir.join("key.info"), "enc.key\nenc.key\n").unwrap();
    let mut args: Vec<&str> = SOURCE.to_vec();
    args.extend([
        "-map", "0:v", "-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-preset", "ultrafast", "-g", "25",
        "-s:v:0", "320x240", "-s:v:1", "160x120", "-c:a", "aac", "-f", "hls", "-hls_time", "1",
        "-hls_playlist_type", "vod", "-hls_key_info_file", "key.info", "-master_pl_name", "master.m3u8",
        "-var_stream_map", "v:0,agroup:aud v:1,agroup:aud a:0,agroup:aud,default:yes",
        "-hls_segment_filename", "s_%v_%03d.ts", "p_%v.m3u8",
    ]);
    ffmpeg(dir, &args);
}

/// One fMP4 variant with audio inside.
fn make_fmp4(dir: &Path) {
    let mut args: Vec<&str> = SOURCE.to_vec();
    args.extend([
        "-c:v", "libx264", "-preset", "ultrafast", "-g", "25", "-c:a", "aac", "-f", "hls", "-hls_time", "1",
        "-hls_playlist_type", "vod", "-hls_segment_type", "fmp4", "-hls_fmp4_init_filename", "init.mp4",
        "-hls_segment_filename", "f_%03d.m4s", "index.m3u8",
    ]);
    ffmpeg(dir, &args);
}

/// Static files; every `drop_every`-th segment request is cut off halfway.
async fn serve(dir: PathBuf, drop_every: u64) -> String {
    serve_slow(dir, drop_every, Duration::ZERO, Arc::new(AtomicU64::new(0)), 0).await
}

/// `segments` counts segment requests.
/// The first `refuse` segment requests are answered 403 (like a bot check).
async fn serve_slow(dir: PathBuf, drop_every: u64, delay: Duration, segments: Arc<AtomicU64>, refuse: u64) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let counter = Arc::new(AtomicU64::new(0));
    let refused = Arc::new(AtomicU64::new(0));
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let (dir, counter, segments, refused) = (dir.clone(), counter.clone(), segments.clone(), refused.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let req = String::from_utf8_lossy(&buf);
                let path = req.split_whitespace().nth(1).unwrap_or("/").trim_start_matches('/').to_string();
                let is_segment = path.ends_with(".ts") || path.ends_with(".m4s");
                if is_segment && refused.fetch_add(1, Ordering::SeqCst) < refuse {
                    let _ = sock.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                let Ok(body) = std::fs::read(dir.join(&path)) else {
                    let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                };
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(head.as_bytes()).await;
                let segment = path.ends_with(".ts") || path.ends_with(".m4s");
                if segment {
                    segments.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(delay).await;
                }
                if segment && drop_every > 0 && counter.fetch_add(1, Ordering::SeqCst) % drop_every == 0 {
                    let _ = sock.write_all(&body[..body.len() / 2]).await;
                    return; // connection lost halfway
                }
                let _ = sock.write_all(&body).await;
            });
        }
    });
    base
}

async fn finished(m: &Manager, id: i64) -> DownloadInfo {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let d = m.list().into_iter().find(|d| d.id == id).unwrap();
        if matches!(d.state, State::Completed | State::Error) {
            return d;
        }
        assert!(Instant::now() < deadline, "timed out: {d:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// (video height, has audio, duration)
fn probe(path: &Path) -> (u64, bool, f64) {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=codec_type,height:format=duration", "-of", "json"])
        .arg(path)
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let streams = v["streams"].as_array().unwrap();
    let height = streams.iter().find(|s| s["codec_type"] == "video").and_then(|s| s["height"].as_u64()).unwrap_or(0);
    let audio = streams.iter().any(|s| s["codec_type"] == "audio");
    let duration = v["format"]["duration"].as_str().and_then(|d| d.parse().ok()).unwrap_or(0.0);
    (height, audio, duration)
}

fn manager(dir: &Path) -> Manager {
    let m = Manager::with_timeout(&dir.join("t.db"), Duration::from_secs(5), |_| {}).unwrap();
    let mut s = m.settings();
    s.download_dir = dir.join("out").to_string_lossy().into_owned();
    m.set_settings(s).unwrap();
    m
}

#[tokio::test(flavor = "multi_thread")]
async fn encrypted_variants_with_separate_audio() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg not installed, skipped");
        return;
    }
    let dir = temp_dir("enc");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    make_encrypted(&src);
    let base = serve(src, 4).await;
    let m = manager(&dir);
    let id = m
        .add_media(MediaRequest {
            url: format!("{base}master.m3u8"),
            kind: "media".into(),
            stream: "HLS".into(),
            title: "clip".into(),
            height: Some(120),
            ..Default::default()
        })
        .unwrap();
    let d = finished(&m, id).await;
    assert_eq!(d.state, State::Completed, "{:?}", d.error);
    assert_eq!(d.file_name, "clip.mp4");
    let (height, audio, duration) = probe(&Path::new(&d.dir).join(&d.file_name));
    assert_eq!(height, 120, "picked the wrong variant");
    assert!(audio, "separate audio track missing");
    assert!((duration - 6.0).abs() < 0.6, "duration {duration}");
    // Not handed to yt-dlp
    assert!(!std::fs::read_to_string(dir.join("logs").join(format!("download-{id}.log"))).unwrap_or_default().contains("using yt-dlp"));
}

#[tokio::test(flavor = "multi_thread")]
async fn fmp4_stream() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg not installed, skipped");
        return;
    }
    let dir = temp_dir("fmp4");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    make_fmp4(&src);
    let base = serve(src, 0).await;
    let m = manager(&dir);
    let id = m
        .add_media(MediaRequest { url: format!("{base}index.m3u8"), kind: "media".into(), stream: "HLS".into(), title: "f".into(), ..Default::default() })
        .unwrap();
    let d = finished(&m, id).await;
    assert_eq!(d.state, State::Completed, "{:?}", d.error);
    let (height, audio, duration) = probe(&Path::new(&d.dir).join(&d.file_name));
    assert_eq!(height, 240);
    assert!(audio);
    assert!((duration - 6.0).abs() < 0.6, "duration {duration}");
    let mark = std::fs::read_to_string(format!("{}:Zone.Identifier", Path::new(&d.dir).join(&d.file_name).display())).expect("Zone.Identifier stream");
    assert_eq!(mark, format!("[ZoneTransfer]\r\nZoneId=3\r\nHostUrl={base}index.m3u8\r\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_keeps_finished_segments() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg not installed, skipped");
        return;
    }
    let dir = temp_dir("pause");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    make_encrypted(&src);
    let total_segments = std::fs::read_dir(&src).unwrap().filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == "ts")).count() as u64;
    let requests = Arc::new(AtomicU64::new(0));
    let base = serve_slow(src, 0, Duration::from_millis(400), requests.clone(), 0).await;
    let m = manager(&dir);
    let id = m
        .add_media(MediaRequest { url: format!("{base}master.m3u8"), kind: "media".into(), stream: "HLS".into(), title: "p".into(), height: Some(240), ..Default::default() })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while m.list()[0].downloaded == 0 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    m.pause(id);
    while m.list()[0].state != State::Paused {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let before = requests.load(Ordering::SeqCst);
    m.resume(id);
    let d = finished(&m, id).await;
    assert_eq!(d.state, State::Completed, "{:?}", d.error);
    let (height, audio, _) = probe(&Path::new(&d.dir).join(&d.file_name));
    assert_eq!((height, audio), (240, true));
    // The 240p video and the audio playlist are half of all segments; finished ones are not fetched again.
    let needed = total_segments * 2 / 3;
    let all = requests.load(Ordering::SeqCst);
    assert!(all < needed + 8 + 1, "segments requested {all} (before pause {before}, needed {needed})");
}

/// A server that ignores Range (the test server always answers 200 with the whole file) must
/// not have the whole file saved as every segment of a byte-range playlist.
#[tokio::test(flavor = "multi_thread")]
async fn ignored_byte_range_is_not_saved_as_a_segment() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg not installed, skipped");
        return;
    }
    let dir = temp_dir("byterange");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let mut args: Vec<&str> = SOURCE.to_vec();
    args.extend([
        "-c:v", "libx264", "-preset", "ultrafast", "-g", "25", "-c:a", "aac", "-f", "hls", "-hls_time", "1",
        "-hls_playlist_type", "vod", "-hls_segment_type", "fmp4", "-hls_flags", "single_file", "index.m3u8",
    ]);
    ffmpeg(&src, &args);
    assert!(std::fs::read_to_string(src.join("index.m3u8")).unwrap().contains("#EXT-X-BYTERANGE"));
    let base = serve(src, 0).await;
    let m = manager(&dir);
    let id = m
        .add_media(MediaRequest { url: format!("{base}index.m3u8"), kind: "media".into(), stream: "HLS".into(), title: "b".into(), ..Default::default() })
        .unwrap();
    finished(&m, id).await;
    let log = std::fs::read_to_string(dir.join("logs").join(format!("download-{id}.log"))).unwrap_or_default();
    assert!(log.contains("Server ignored the byte range") && log.contains("using yt-dlp"), "not refused: {log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_segments_go_to_ytdlp() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg not installed, skipped");
        return;
    }
    let dir = temp_dir("refused");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    make_fmp4(&src);
    // Our client gets 403 for the first segments (a bot check); yt-dlp then gets them.
    let base = serve_slow(src, 0, Duration::ZERO, Arc::new(AtomicU64::new(0)), 2).await;
    let m = manager(&dir);
    let started = Instant::now();
    let id = m
        .add_media(MediaRequest { url: format!("{base}index.m3u8"), kind: "media".into(), stream: "HLS".into(), title: "r".into(), ..Default::default() })
        .unwrap();
    let d = finished(&m, id).await;
    assert_eq!(d.state, State::Completed, "{:?}", d.error);
    let (height, audio, _) = probe(&Path::new(&d.dir).join(&d.file_name));
    assert_eq!((height, audio), (240, true));
    assert!(started.elapsed() < Duration::from_secs(60), "no fast switch to yt-dlp");
    let log = std::fs::read_to_string(dir.join("logs").join(format!("download-{id}.log"))).unwrap_or_default();
    assert!(log.contains("HTTP 403"), "fallback not logged: {log}");
}

/// yt-dlp through the resident worker: an analysis starts at once (yt-dlp.exe needs ~2 s
/// just to start), and a download pauses (cancel) and continues to a file with a Turkish name.
#[tokio::test(flavor = "multi_thread")]
async fn ytdlp_runs_through_the_resident_worker() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg not installed, skipped");
        return;
    }
    let dir = temp_dir("worker");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    make_encrypted(&src);
    let base = serve_slow(src, 0, Duration::from_millis(300), Arc::new(AtomicU64::new(0)), 0).await;
    let m = manager(&dir);
    let page = || MediaRequest { url: format!("{base}master.m3u8"), kind: "page".into(), title: "Türkçe ğüşı".into(), ..Default::default() };
    let first = m.probe(page()).await;
    assert_eq!(first["via"], "yt-dlp", "{first}");
    let started = Instant::now();
    let r = m.probe(page()).await;
    assert!(r["options"].as_array().is_some_and(|o| !o.is_empty()), "{r}");
    assert!(started.elapsed() < Duration::from_millis(1500), "analysis took {:?}", started.elapsed());

    let id = m.add_media(page()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while m.list()[0].downloaded == 0 {
        assert!(Instant::now() < deadline, "{:?}", m.list()[0]);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    m.pause(id);
    let deadline = Instant::now() + Duration::from_secs(10);
    while m.list()[0].state != State::Paused {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    m.resume(id);
    let d = finished(&m, id).await;
    assert_eq!(d.state, State::Completed, "{:?}", d.error);
    assert!(d.file_name.starts_with("Türkçe ğüşı"), "{}", d.file_name);
    let (height, audio, duration) = probe(&Path::new(&d.dir).join(&d.file_name));
    assert_eq!((height, audio), (240, true));
    assert!((duration - 6.0).abs() < 0.6, "{duration}");
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_server_fails_without_ytdlp() {
    let dir = temp_dir("nohost");
    let m = manager(&dir);
    // .invalid never resolves (RFC 2606)
    let id = m
        .add_media(MediaRequest { url: "https://cdn.example.invalid/v/index.m3u8".into(), kind: "media".into(), stream: "HLS".into(), title: "n".into(), ..Default::default() })
        .unwrap();
    let d = wait_for_error(&m, id).await;
    assert!(d.error.as_deref().unwrap_or("").contains("dns error"), "{:?}", d.error);
    let log = std::fs::read_to_string(dir.join("logs").join(format!("download-{id}.log"))).unwrap_or_default();
    assert!(!log.contains("using yt-dlp"), "went to yt-dlp: {log}");
}

/// The first failure (automatic new tries come later and are not waited for).
async fn wait_for_error(m: &Manager, id: i64) -> DownloadInfo {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let d = m.list().into_iter().find(|d| d.id == id).unwrap();
        if d.state == State::Error {
            return d;
        }
        assert!(Instant::now() < deadline, "timed out: {d:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn finished_video_without_end_marker() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg not installed, skipped");
        return;
    }
    let dir = temp_dir("noend");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    make_fmp4(&src);
    // Some players serve finished videos without #EXT-X-ENDLIST (and without a playlist type).
    let index = std::fs::read_to_string(src.join("index.m3u8")).unwrap();
    let stripped: String = index.lines().filter(|l| !l.starts_with("#EXT-X-ENDLIST") && !l.starts_with("#EXT-X-PLAYLIST-TYPE")).map(|l| format!("{l}
")).collect();
    std::fs::write(src.join("index.m3u8"), stripped).unwrap();
    let base = serve(src, 0).await;
    let m = manager(&dir);
    let id = m
        .add_media(MediaRequest { url: format!("{base}index.m3u8"), kind: "media".into(), stream: "HLS".into(), title: "n".into(), ..Default::default() })
        .unwrap();
    let d = finished(&m, id).await;
    assert_eq!(d.state, State::Completed, "{:?}", d.error);
    assert!(!dir.join("logs").join(format!("download-{id}.log")).exists(), "handed to yt-dlp instead of the own downloader");
}

#[tokio::test(flavor = "multi_thread")]
async fn quick_analysis_reads_the_master_without_ytdlp() {
    if !have("ffmpeg") {
        eprintln!("ffmpeg not installed, skipped");
        return;
    }
    let dir = temp_dir("quick");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    make_encrypted(&src);
    let base = serve(src, 0).await;
    let m = manager(&dir);
    let started = Instant::now();
    let r = m
        .probe(MediaRequest { url: format!("{base}master.m3u8"), kind: "media".into(), stream: "HLS".into(), ..Default::default() })
        .await;
    assert!(started.elapsed() < Duration::from_secs(1), "took {:?}", started.elapsed());
    let opts = r["options"].as_array().unwrap_or_else(|| panic!("{r}"));
    let heights: Vec<u64> = opts.iter().filter_map(|o| o["height"].as_u64()).collect();
    assert_eq!(heights, [240, 120]);
    assert!(opts[0]["label"].as_str().unwrap().starts_with("MP4 320x240 H.264 (~"), "{}", opts[0]["label"]);
    assert_eq!(opts.last().unwrap()["audio"], true);
    assert!((r["duration"].as_f64().unwrap() - 6.0).abs() < 0.6);
    // Same form as the extension's stream ids (origin with port + path)
    assert!(r["variants"].as_array().unwrap().iter().any(|v| v.as_str().unwrap() == format!("{base}p_1.m3u8")));
}

#[tokio::test(flavor = "multi_thread")]
async fn quick_analysis_of_single_quality_playlists() {
    if !have("ffmpeg") {
        eprintln!("ffmpeg not installed, skipped");
        return;
    }
    let dir = temp_dir("quick-single");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    make_encrypted(&src);
    make_fmp4(&src);
    let base = serve(src, 0).await;
    let m = manager(&dir);
    // Encrypted TS variant without its master, and an fMP4 playlist with an init segment.
    for name in ["p_0.m3u8", "index.m3u8"] {
        let started = Instant::now();
        let r = m.probe(MediaRequest { url: format!("{base}{name}"), kind: "media".into(), stream: "HLS".into(), ..Default::default() }).await;
        assert!(started.elapsed() < Duration::from_secs(2), "{name} took {:?}", started.elapsed());
        assert_eq!(r["via"], "hls-single", "{name}: {r}");
        let label = r["options"][0]["label"].as_str().unwrap();
        assert!(label.starts_with("MP4 320x240 H.264 (~"), "{name}: {label}");
        assert!((r["duration"].as_f64().unwrap() - 6.0).abs() < 0.6, "{name}: {r}");
    }
}

/// Like a server with a per-IP limit: more than `max` segment requests at once get 429.
async fn serve_limited(dir: PathBuf, max: u64, refused: Arc<AtomicU64>) -> String {
    serve_limited_with(dir, max, refused, "429 Too Many Requests\r\nRetry-After: 1").await
}

/// Like `serve_limited`, refusing with `status` (the status line's rest plus extra headers).
async fn serve_limited_with(dir: PathBuf, max: u64, refused: Arc<AtomicU64>, status: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let in_flight = Arc::new(AtomicU64::new(0));
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let (dir, in_flight, refused) = (dir.clone(), in_flight.clone(), refused.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let req = String::from_utf8_lossy(&buf);
                let path = req.split_whitespace().nth(1).unwrap_or("/").trim_start_matches('/').to_string();
                let segment = path.ends_with(".ts");
                if segment && in_flight.fetch_add(1, Ordering::SeqCst) >= max {
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    refused.fetch_add(1, Ordering::SeqCst);
                    let _ = sock.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await;
                    return;
                }
                let body = std::fs::read(dir.join(&path)).unwrap_or_default();
                if segment {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                if segment {
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                }
            });
        }
    });
    base
}

#[tokio::test(flavor = "multi_thread")]
async fn too_many_requests_slows_down_instead_of_failing() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg not installed, skipped");
        return;
    }
    let dir = temp_dir("limited");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    make_encrypted(&src);
    let refused = Arc::new(AtomicU64::new(0));
    let base = serve_limited(src, 2, refused.clone()).await;
    let m = manager(&dir);
    let id = m
        .add_media(MediaRequest { url: format!("{base}master.m3u8"), kind: "media".into(), stream: "HLS".into(), title: "lim".into(), height: Some(240), ..Default::default() })
        .unwrap();
    let d = finished(&m, id).await;
    assert_eq!(d.state, State::Completed, "{:?}", d.error);
    assert!(refused.load(Ordering::SeqCst) > 0, "the limit was never hit");
    // Finished by the own downloader, not handed to yt-dlp
    assert!(!std::fs::read_to_string(dir.join("logs").join(format!("download-{id}.log"))).unwrap_or_default().contains("using yt-dlp"));
}

#[tokio::test(flavor = "multi_thread")]
async fn expired_link_is_refreshed_and_downloaded() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg not installed, skipped");
        return;
    }
    let dir = temp_dir("refresh");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    make_fmp4(&src);
    let base = serve(src, 0).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let m = Manager::with_timeout(&dir.join("t.db"), Duration::from_secs(5), move |e| {
        if let engine::Event::Refresh { id, info } = e {
            let _ = tx.send((id, info));
        }
    })
    .unwrap();
    let mut s = m.settings();
    s.download_dir = dir.join("out").to_string_lossy().into_owned();
    m.set_settings(s).unwrap();
    // The captured address no longer works (like an expired token): 404 on this server.
    let id = m
        .add_media(MediaRequest {
            url: format!("{base}expired/index.m3u8"),
            kind: "media".into(),
            stream: "HLS".into(),
            title: "ep".into(),
            refresh: Some(serde_json::json!({ "page": "https://example.test/ep1" })),
            // Captured ten minutes ago: old enough to have expired
            resolved_at: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64 - 600,
            ..Default::default()
        })
        .unwrap();
    let (asked, info) = tokio::time::timeout(Duration::from_secs(60), rx.recv()).await.expect("no refresh asked").unwrap();
    assert_eq!(asked, id);
    assert_eq!(info["page"], "https://example.test/ep1");
    assert!(m.refresh_pending().iter().any(|(i, _)| *i == id));
    assert!(m.refresh_media(id, MediaRequest { url: format!("{base}index.m3u8"), stream: "HLS".into(), ..Default::default() }));
    let d = finished(&m, id).await;
    assert_eq!(d.state, State::Completed, "{:?}", d.error);
    assert_eq!(d.file_name, "ep.mp4");
}

/// A request quota per time window: after `quota` segment requests the server answers 429
/// with Retry-After until the window (`window` seconds from the first refusal) is over.
async fn serve_quota(dir: PathBuf, quota: u64, window: u64, refused: Arc<AtomicU64>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let state = Arc::new(std::sync::Mutex::new((0u64, None::<Instant>)));
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let (dir, state, refused) = (dir.clone(), state.clone(), refused.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let req = String::from_utf8_lossy(&buf);
                let path = req.split_whitespace().nth(1).unwrap_or("/").trim_start_matches('/').to_string();
                if path.ends_with(".ts") {
                    let wait = {
                        let mut s = state.lock().unwrap();
                        if let Some(until) = s.1 {
                            if Instant::now() >= until {
                                *s = (0, None); // new window
                            }
                        }
                        s.0 += 1;
                        if s.0 > quota {
                            let until = *s.1.get_or_insert(Instant::now() + Duration::from_secs(window));
                            Some(until.saturating_duration_since(Instant::now()).as_secs().max(1))
                        } else {
                            None
                        }
                    };
                    if let Some(w) = wait {
                        refused.fetch_add(1, Ordering::SeqCst);
                        let head = format!("HTTP/1.1 429 Too Many Requests\r\nRetry-After: {w}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        let _ = sock.write_all(head.as_bytes()).await;
                        return;
                    }
                }
                let body = std::fs::read(dir.join(&path)).unwrap_or_default();
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            });
        }
    });
    base
}

#[tokio::test(flavor = "multi_thread")]
async fn request_quota_waits_as_asked_and_goes_on() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg not installed, skipped");
        return;
    }
    let dir = temp_dir("quota");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    make_encrypted(&src); // 6 video + 6 audio segments
    let refused = Arc::new(AtomicU64::new(0));
    let base = serve_quota(src, 4, 2, refused.clone()).await;
    let m = manager(&dir);
    let started = Instant::now();
    let id = m
        .add_media(MediaRequest { url: format!("{base}master.m3u8"), kind: "media".into(), stream: "HLS".into(), title: "q".into(), height: Some(240), ..Default::default() })
        .unwrap();
    let d = finished(&m, id).await;
    assert_eq!(d.state, State::Completed, "{:?}", d.error);
    assert!(refused.load(Ordering::SeqCst) > 0, "the quota was never hit");
    assert!(started.elapsed() < Duration::from_secs(30), "took {:?}", started.elapsed());
    let log = std::fs::read_to_string(dir.join("logs").join(format!("download-{id}.log"))).unwrap_or_default();
    assert!(log.contains("all connections pause"), "{log}");
    assert!(!log.contains("using yt-dlp"), "{log}");
}

/// A minimal HTTP proxy (plain requests with an absolute address, and CONNECT) that counts
/// the connections it carried.
async fn fake_proxy(used: Arc<AtomicU64>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let used = used.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match client.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                let line = head.lines().next().unwrap_or("").to_string();
                let mut parts = line.split_whitespace();
                let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                used.fetch_add(1, Ordering::SeqCst);
                if method == "CONNECT" {
                    let Ok(mut up) = tokio::net::TcpStream::connect(target).await else { return };
                    let _ = client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await;
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut up).await;
                } else {
                    let u = reqwest::Url::parse(target).unwrap();
                    let addr = format!("{}:{}", u.host_str().unwrap(), u.port_or_known_default().unwrap());
                    let Ok(mut up) = tokio::net::TcpStream::connect(addr).await else { return };
                    let rest = &head[line.len()..];
                    let _ = up.write_all(format!("{method} {} HTTP/1.1{rest}", u.path()).as_bytes()).await;
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut up).await;
                }
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread")]
async fn ip_rotation_spreads_connections_over_the_pool() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg not installed, skipped");
        return;
    }
    let dir = temp_dir("rotate");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    make_encrypted(&src);
    let base = serve(src, 0).await;
    let (a, b) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let (pa, pb) = (fake_proxy(a.clone()).await, fake_proxy(b.clone()).await);
    let m = manager(&dir);
    let mut s = m.settings();
    s.proxy_rotation = true;
    s.proxy_list = format!("127.0.0.1:{pa}\n127.0.0.1:{pb}:user:pass\n");
    m.set_settings(s).unwrap();
    for _ in 0..50 {
        if engine::proxy_status().0 == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(engine::proxy_status().0, 2);
    let id = m
        .add_media(MediaRequest { url: format!("{base}master.m3u8"), kind: "media".into(), stream: "HLS".into(), title: "rot".into(), height: Some(240), ..Default::default() })
        .unwrap();
    let d = finished(&m, id).await;
    assert_eq!(d.state, State::Completed, "{:?}", d.error);
    let (ua, ub) = (a.load(Ordering::SeqCst), b.load(Ordering::SeqCst));
    assert!(ua > 0 && ub > 0, "connections: {ua} / {ub}");
}

#[tokio::test(flavor = "multi_thread")]
async fn refusal_under_load_slows_down_instead_of_yt_dlp() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("ffmpeg not installed, skipped");
        return;
    }
    let dir = temp_dir("load403");
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    make_encrypted(&src);
    let refused = Arc::new(AtomicU64::new(0));
    // More than two segments at once: 403 (a server that answers load with "forbidden")
    let base = serve_limited_with(src, 2, refused.clone(), "403 Forbidden").await;
    let m = manager(&dir);
    let id = m
        .add_media(MediaRequest { url: format!("{base}master.m3u8"), kind: "media".into(), stream: "HLS".into(), title: "load".into(), height: Some(240), ..Default::default() })
        .unwrap();
    let d = finished(&m, id).await;
    assert_eq!(d.state, State::Completed, "{:?}", d.error);
    assert!(refused.load(Ordering::SeqCst) > 0, "the limit was never hit");
    let log = std::fs::read_to_string(dir.join("logs").join(format!("download-{id}.log"))).unwrap_or_default();
    assert!(!log.contains("using yt-dlp"), "{log}");
}
