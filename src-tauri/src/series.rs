//! Series downloads: the series window (ui/series.html) is part of the app, the episode pages
//! are opened by the browser extension in the user's own Chrome (sites behind Cloudflare and
//! the like trust it). The window posts a job here; the extension's runner page takes it over
//! the bridge, reports every episode back and is told when to stop.

use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use engine::Manager;
use serde_json::{Value, json};
use tauri::AppHandle;

#[derive(Default)]
struct Job {
    /// Form settings plus the clicks learned for the site.
    spec: Value,
    taken: bool,
    stop: bool,
    done: bool,
    rows: Value,
    summary: String,
    /// Clicks the runner learned on the first episode, for the window to keep.
    learned: Option<Value>,
    started: Option<Instant>,
}

fn job() -> MutexGuard<'static, Option<Job>> {
    static J: OnceLock<Mutex<Option<Job>>> = OnceLock::new();
    J.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// When the runner page last asked for work, and when it was last opened.
fn runner_times() -> MutexGuard<'static, (Option<Instant>, Option<Instant>)> {
    static T: OnceLock<Mutex<(Option<Instant>, Option<Instant>)>> = OnceLock::new();
    T.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn seen_runner() {
    runner_times().0 = Some(Instant::now());
}

/// A download needs a fresh stream address (engine event; must not call the engine).
/// The runner page finds it; if no runner is open, one is started in the browser.
pub fn refresh_requested() {
    let mut t = runner_times();
    let recent = |i: Option<Instant>, secs| i.is_some_and(|i| i.elapsed().as_secs() < secs);
    if recent(t.0, 10) || recent(t.1, 60) {
        return;
    }
    t.1 = Some(Instant::now());
    drop(t);
    std::thread::spawn(|| {
        let _ = open_runner();
    });
}

/// Opens the series window.
pub fn open_window(app: &AppHandle) {
    crate::pending::create_window_with(app, "series".into(), "series.html".into(), "Series download", (900.0, 680.0), false, true);
}

/// Starts a run: keeps the job and opens the bridge's runner address in Chrome, where the
/// extension replaces it with its runner page (Chrome does not open extension pages itself).
#[tauri::command]
pub fn series_start(spec: Value) -> Result<(), String> {
    *job() = Some(Job { spec, rows: json!([]), started: Some(Instant::now()), ..Default::default() });
    // A runner page that is still open (it asks every few seconds) takes the job itself:
    // launching Chrome again would bring it to the front, e.g. over a game.
    let mut t = runner_times();
    if t.0.is_some_and(|seen| seen.elapsed().as_secs() < 10) {
        return Ok(());
    }
    t.1 = Some(Instant::now());
    drop(t);
    open_runner()
}

/// Opens the bridge's runner address in the browser that has the extension.
fn open_runner() -> Result<(), String> {
    let url = format!("http://127.0.0.1:{}/series-run", crate::bridge::port());
    // DOWNLOADMANAGER_BROWSER: another browser (with the extension) to use instead of Chrome.
    let chrome = std::env::var("DOWNLOADMANAGER_BROWSER").ok().or_else(|| ["HKLM", "HKCU"].iter().find_map(|hive| {
        let out = Command::new("reg")
            .args(["query", &format!(r"{hive}\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\chrome.exe"), "/ve"])
            .creation_flags(0x0800_0000)
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let path = text.lines().find(|l| l.contains("REG_SZ"))?.split("REG_SZ").nth(1)?.trim().to_string();
        std::path::Path::new(&path).is_file().then_some(path)
    }));
    let spawned = match chrome {
        Some(chrome) => Command::new(chrome).arg(&url).spawn(),
        None => Command::new("explorer.exe").arg(&url).spawn(),
    };
    spawned.map(|_| ()).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn series_stop() {
    if let Some(j) = job().as_mut() {
        j.stop = true;
        if !j.taken {
            j.done = true;
        }
    }
}

/// What the window shows: the runner's rows and summary; `learned` is handed over once.
#[tauri::command]
pub fn series_state() -> Value {
    let mut guard = job();
    let Some(j) = guard.as_mut() else { return json!({ "idle": true }) };
    json!({
        "taken": j.taken,
        "done": j.done,
        "rows": j.rows,
        "summary": j.summary,
        "learned": j.learned.take(),
        "waited": j.started.map(|s| s.elapsed().as_secs()).unwrap_or(0),
    })
}

// ---------------------------------------------------------------- bridge side (extension)

/// POST /series/job: the waiting job for the runner page (once). Without one, a runner
/// opened for downloads that need fresh addresses only does that.
pub fn take_job(engine: &Manager) -> Value {
    seen_runner();
    let mut guard = job();
    match guard.as_mut() {
        Some(j) if !j.taken && !j.done => {
            j.taken = true;
            json!({ "job": j.spec })
        }
        _ if !engine.refresh_pending().is_empty() => json!({ "job": { "refreshOnly": true } }),
        _ => json!({ "job": null }),
    }
}

/// Work for the runner besides the episodes: downloads waiting for a fresh address, and
/// whether it should stay open for more (the main queue still has downloads to do).
fn refresh_work(engine: &Manager) -> (Value, bool) {
    let pending: Vec<Value> = engine.refresh_pending().into_iter().map(|(id, info)| json!({ "id": id, "info": info })).collect();
    let keep = !pending.is_empty() || engine.any_queue_busy();
    (json!(pending), keep)
}

/// POST /series/update: progress from the runner; answers whether to stop, which
/// downloads need a fresh address, and whether to stay open.
pub fn update(engine: &Manager, body: &Value) -> Value {
    seen_runner();
    let (refresh, keep) = refresh_work(engine);
    let mut guard = job();
    let Some(j) = guard.as_mut() else { return json!({ "stop": false, "refresh": refresh, "keep": keep }) };
    if body["rows"].is_array() {
        j.rows = body["rows"].clone();
    }
    if let Some(s) = body["summary"].as_str() {
        j.summary = s.to_string();
    }
    if body["learned"].is_object() {
        j.learned = Some(body["learned"].clone());
    }
    if body["done"].as_bool() == Some(true) {
        j.done = true;
    }
    json!({ "stop": j.stop, "refresh": refresh, "keep": keep })
}
