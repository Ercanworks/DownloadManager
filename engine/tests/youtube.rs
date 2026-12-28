//! YouTube through the own downloader (yt-dlp only finds the addresses). Needs the network:
//! `cargo test -p engine --test youtube -- --ignored --nocapture`

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use engine::{Manager, MediaRequest, State};

const VIDEO: &str = "https://www.youtube.com/watch?v=aqz-KE-bpKQ";

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("downloadmanager-yt-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn find_logs(dir: &Path, out: &mut String) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            find_logs(&p, out);
        } else if p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("download-")) {
            out.push_str(&std::fs::read_to_string(&p).unwrap_or_default());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn youtube_1080p_with_pause() {
    let dir = temp_dir("1080");
    let m = Manager::with_timeout(&dir.join("t.db"), Duration::from_secs(30), |_| {}).unwrap();
    let mut s = m.settings();
    s.download_dir = dir.join("out").to_string_lossy().into_owned();
    m.set_settings(s).unwrap();

    let page = MediaRequest { url: VIDEO.into(), kind: "page".into(), page_url: VIDEO.into(), ..Default::default() };
    let info = m.probe(page.clone()).await;
    let opt = info["options"].as_array().unwrap().iter().find(|o| o["height"] == 1080).cloned().expect("no 1080p option");
    let selector = opt["selector"].as_str().unwrap().to_string();
    eprintln!("selector {selector}");

    let started = Instant::now();
    let id = m.add_media(MediaRequest { selector: Some(selector), height: Some(1080), ..page }).unwrap();
    // Pause once about 50 MB are in, then continue.
    let deadline = Instant::now() + Duration::from_secs(60);
    while m.list()[0].downloaded < 50 << 20 {
        assert!(Instant::now() < deadline, "{:?}", m.list()[0]);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    m.pause(id);
    while m.list()[0].state != State::Paused {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    eprintln!("paused at {} MB", m.list()[0].downloaded >> 20);
    m.resume(id);
    let deadline = Instant::now() + Duration::from_secs(300);
    let mut saw_joining = false;
    let d = loop {
        let d = m.list().into_iter().find(|d| d.id == id).unwrap();
        if matches!(d.state, State::Completed | State::Error) {
            break d;
        }
        saw_joining |= d.joining;
        assert!(Instant::now() < deadline, "timed out: {d:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let secs = started.elapsed().as_secs_f64();
    let mut log = String::new();
    find_logs(&dir, &mut log);
    eprintln!("log:\n{log}");
    assert_eq!(d.state, State::Completed, "{:?}", d.error);
    eprintln!("{} — {} MB in {secs:.1} s ({:.1} MB/s)", d.file_name, d.total.unwrap_or(0) >> 20, d.total.unwrap_or(0) as f64 / 1048576.0 / secs);
    assert!(!log.contains("using yt-dlp"), "fell back to yt-dlp");
    assert!(saw_joining, "joining the parts was not shown");

    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=codec_type,height:format=duration", "-of", "json"])
        .arg(Path::new(&d.dir).join(&d.file_name))
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let streams = v["streams"].as_array().unwrap();
    assert!(streams.iter().any(|s| s["codec_type"] == "video" && s["height"] == 1080), "{v}");
    assert!(streams.iter().any(|s| s["codec_type"] == "audio"), "{v}");
    let duration: f64 = v["format"]["duration"].as_str().unwrap().parse().unwrap();
    assert!((duration - 634.5).abs() < 2.0, "{duration}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// With a speed limit (like the user's 60 KB/s) parts, connections and bytes show at once,
/// not only after a whole 10 MB part has come in.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn youtube_details_show_parts_under_a_speed_limit() {
    let dir = temp_dir("limit");
    let m = Manager::with_timeout(&dir.join("t.db"), Duration::from_secs(30), |_| {}).unwrap();
    let mut s = m.settings();
    s.download_dir = dir.join("out").to_string_lossy().into_owned();
    s.speed_limit_on = true;
    s.speed_limit_kb = 2000;
    m.set_settings(s).unwrap();
    let page = MediaRequest { url: VIDEO.into(), kind: "page".into(), page_url: VIDEO.into(), height: Some(1080), ..Default::default() };
    let id = m.add_media(MediaRequest { selector: Some("299+ba[ext=m4a]".into()), ..page }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let d = loop {
        let d = m.list().into_iter().find(|d| d.id == id).unwrap();
        if d.downloaded > 0 && d.connections > 0 && d.active.iter().any(|a| *a) {
            break d;
        }
        assert!(Instant::now() < deadline, "nothing shown: {d:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    eprintln!("parts {} connections {} downloaded {} total {:?}", d.segments.len(), d.connections, d.downloaded, d.total);
    // 257.6 MB video in 10 MB parts (25) + the audio's parts; together exactly the total.
    assert!(d.segments.len() >= 26, "{}", d.segments.len());
    // The details list the connections, not the parts.
    assert!((1..=8).contains(&d.lanes.len()), "{:?}", d.lanes);
    assert_eq!(d.total, Some(d.segments.iter().map(|s| s.end - s.start).sum()));
    assert!(d.downloaded < 20 << 20, "the limit is not applied: {}", d.downloaded);
    m.pause(id);
    let _ = std::fs::remove_dir_all(&dir);
}

/// How long a download waits before the first byte, after the quality menu's analysis.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn youtube_time_to_first_byte() {
    let dir = temp_dir("ttfb");
    let m = Manager::with_timeout(&dir.join("t.db"), Duration::from_secs(30), |_| {}).unwrap();
    let mut s = m.settings();
    s.download_dir = dir.join("out").to_string_lossy().into_owned();
    m.set_settings(s).unwrap();
    let page = MediaRequest { url: VIDEO.into(), kind: "page".into(), page_url: VIDEO.into(), ..Default::default() };
    let t = Instant::now();
    let info = m.probe(page.clone()).await;
    eprintln!("analysis {:?}", t.elapsed());
    let opt = info["options"].as_array().unwrap().iter().find(|o| o["height"] == 1080).cloned().unwrap();
    let t = Instant::now();
    let id = m.add_media(MediaRequest { selector: opt["selector"].as_str().map(str::to_string), height: Some(1080), ..page }).unwrap();
    while m.list().into_iter().find(|d| d.id == id).unwrap().downloaded == 0 {
        assert!(t.elapsed() < Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let first = t.elapsed();
    eprintln!("first byte after {first:?}");
    // The menu's analysis is used again: no second trip to YouTube (that took ~2 s).
    assert!(first < Duration::from_secs(1), "{first:?}");
    m.pause(id);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The extension asks for the analysis when the quality menu opens; a quality picked while it
/// runs waits for it (no second trip to YouTube) and starts as soon as it is done.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn youtube_download_waits_for_a_running_analysis() {
    let dir = temp_dir("prefetch");
    let m = Manager::with_timeout(&dir.join("t.db"), Duration::from_secs(30), |_| {}).unwrap();
    let mut s = m.settings();
    s.download_dir = dir.join("out").to_string_lossy().into_owned();
    m.set_settings(s).unwrap();
    // A different form of the same video's address than the download's.
    let menu = MediaRequest { url: format!("{VIDEO}&t=5s"), kind: "page".into(), ..Default::default() };
    let page = MediaRequest { url: VIDEO.into(), kind: "page".into(), page_url: VIDEO.into(), height: Some(1080), ..Default::default() };
    let t = Instant::now();
    let (analysis, first) = tokio::join!(
        async {
            m.probe(menu).await;
            t.elapsed()
        },
        async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let id = m.add_media(MediaRequest { selector: Some("299+ba[ext=m4a]/299+ba/299".into()), ..page }).unwrap();
            while m.list().into_iter().find(|d| d.id == id).unwrap().downloaded == 0 {
                assert!(t.elapsed() < Duration::from_secs(30));
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            m.pause(id);
            t.elapsed()
        }
    );
    eprintln!("analysis done after {analysis:?}, first byte after {first:?}");
    let mut log = String::new();
    find_logs(&dir, &mut log);
    assert!(!log.contains("using yt-dlp") && !log.contains("analysing again"), "{log}");
    assert!(first < analysis + Duration::from_millis(800), "the download did not use the running analysis");
    let _ = std::fs::remove_dir_all(&dir);
}
