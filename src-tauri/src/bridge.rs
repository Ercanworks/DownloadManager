//! Local HTTP bridge for the browser extension (127.0.0.1:47821, same API as the
//! Python version) and the native messaging host that starts the app on demand.

use std::io::{Read, Write};
use std::sync::Arc;

use engine::{file_name_from_url, Manager, MediaRequest, State};
use tauri::{AppHandle, Emitter as _, Manager as _};

use crate::pending::{self, Pending};
use serde_json::{json, Value};
use tiny_http::{Header, Method, Response, Server};

pub const PORT: u16 = 47821;
const HOST_NAME: &str = "com.ercanworks.downloadmanager";
const EXTENSION_ID: &str = "omepfcnmppcbkammgadkijkhejhbaabi";

/// Starts the bridge on its own thread. Returns false if the port is taken.
/// The bridge's port; DOWNLOADMANAGER_PORT: for testing next to another running copy.
pub fn port() -> u16 {
    std::env::var("DOWNLOADMANAGER_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(PORT)
}

pub fn start(engine: Arc<Manager>, app: AppHandle) -> bool {
    let port = port();
    let Ok(server) = Server::http(("127.0.0.1", port)) else { return false };
    std::thread::spawn(move || {
        for request in server.incoming_requests() {
            let (engine, app) = (engine.clone(), app.clone());
            // Analysis can take a minute; never block other requests.
            std::thread::spawn(move || handle(&engine, &app, request));
        }
    });
    true
}

fn handle(engine: &Manager, app: &AppHandle, mut request: tiny_http::Request) {
    // Web pages always send their own Origin and cannot fake an extension origin.
    let origin = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Origin"))
        .map(|h| h.value.as_str().to_string())
        .unwrap_or_default();
    // Only our own extension: other extensions have no business adding downloads.
    let allowed = origin.is_empty() || origin.trim_end_matches('/') == format!("chrome-extension://{EXTENSION_ID}");
    // DNS rebinding: a page whose own name points to 127.0.0.1 sends that name as Host.
    let host = request.headers().iter().find(|h| h.field.equiv("Host")).map(|h| h.value.as_str().to_ascii_lowercase()).unwrap_or_default();
    let allowed = allowed && (host.is_empty() || [format!("127.0.0.1:{}", port()), format!("localhost:{}", port())].contains(&host));
    let path = request.url().split('?').next().unwrap_or("").to_string();
    let method = request.method().clone();

    let (code, body) = if !allowed {
        (403, json!({ "error": "forbidden" }))
    } else {
        match (method, path.as_str()) {
            (Method::Get, "/ping") => (200, json!({ "app": "Download Manager" })),
            (Method::Get, "/jobs") => (200, jobs(engine)),
            // "Download all links" / "Download selected links" from the page's menu.
            (Method::Post, "/links") => {
                let mut raw = Vec::new();
                let _ = request.as_reader().take(16_000_000).read_to_end(&mut raw);
                match serde_json::from_slice::<crate::links::Page>(&raw) {
                    Ok(page) => {
                        crate::links::open(app, page);
                        (200, json!({ "ok": true }))
                    }
                    Err(_) => (400, json!({ "error": "invalid request" })),
                }
            }
            // Sites whose downloads the extension leaves to the browser.
            (Method::Get, "/rules") => (200, json!({ "exceptions": engine.settings().capture_exceptions })),
            (Method::Post, "/series") => {
                crate::series::open_window(app);
                (200, json!({ "ok": true }))
            }
            // POST: taking the job changes state, and a web page's GET (an <img>) carries no Origin.
            (Method::Post, "/series/job") => (200, crate::series::take_job(engine)),
            (Method::Post, "/series/update") => {
                let mut raw = Vec::new();
                let _ = request.as_reader().take(4_000_000).read_to_end(&mut raw);
                (200, crate::series::update(engine, &serde_json::from_slice(&raw).unwrap_or(Value::Null)))
            }
            // A fresh stream address found by the runner (or none: `failed`).
            (Method::Post, "/series/refreshed") => {
                let mut raw = Vec::new();
                let _ = request.as_reader().take(4_000_000).read_to_end(&mut raw);
                let extra: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
                let id = extra["id"].as_i64().unwrap_or(-1);
                match serde_json::from_value::<MediaRequest>(extra.clone()) {
                    Ok(req) if extra["failed"].as_bool() != Some(true) && req.url.starts_with("http") => {
                        (200, json!({ "ok": engine.refresh_media(id, req) }))
                    }
                    _ => {
                        engine.refresh_failed(id);
                        (200, json!({ "ok": true }))
                    }
                }
            }
            (Method::Get, "/series-run") => {
                // The extension replaces this page with its series runner.
                let page = "<!doctype html><meta charset=utf-8><title>Download Manager</title>                    <body style=\"font:14px Segoe UI,sans-serif;background:#202124;color:#ddd;padding:40px\">                    <p>Starting the series download…</p>                    <p style=\"color:#999\">If nothing happens, the Download Manager extension is not installed in this browser.</p>";
                let header = Header::from_bytes("Content-Type", "text/html; charset=utf-8").expect("valid header");
                let _ = request.respond(Response::from_string(page).with_header(header));
                return;
            }
            (Method::Post, "/add" | "/probe" | "/capture") => {
                let mut raw = Vec::new();
                let _ = request.as_reader().take(4_000_000).read_to_end(&mut raw);
                let extra: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
                match serde_json::from_slice::<MediaRequest>(&raw) {
                    Ok(req) if req.url.starts_with("http://") || req.url.starts_with("https://") => {
                        if path == "/probe" {
                            (200, tauri::async_runtime::block_on(engine.probe(req)))
                        } else if path == "/capture" {
                            capture(app, req, &extra);
                            (200, json!({ "ok": true }))
                        } else if extra["confirm"].as_bool() == Some(true) {
                            confirm_video(app, req, &extra);
                            (200, json!({ "ok": true }))
                        } else {
                            // Series downloads go into the main download queue.
                            let added = if extra["queue"].as_bool() == Some(true) {
                                engine.add_media_queued(req)
                            } else {
                                engine.add_media(req)
                            };
                            match added {
                                Ok(_) => (200, json!({ "ok": true })),
                                Err(e) => (200, json!({ "ok": false, "error": e.to_string() })),
                            }
                        }
                    }
                    _ => (400, json!({ "error": "invalid request" })),
                }
            }
            _ => (404, json!({ "error": "not found" })),
        }
    };
    let header = Header::from_bytes("Content-Type", "application/json").expect("valid header");
    let _ = request.respond(Response::from_string(body.to_string()).with_status_code(code).with_header(header));
}

/// A download taken over from the browser: ask like IDM's "Download File Info".
fn capture(app: &AppHandle, req: MediaRequest, extra: &Value) {
    let chrome_name = extra["filename"].as_str().unwrap_or("");
    let file_name = std::path::Path::new(chrome_name)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| file_name_from_url(&req.url));
    let size = extra["size"].as_u64().filter(|&s| s > 0);
    let headers = req.http_headers();
    // The new address of a download that waits for one ("Refresh download address").
    if let Some(state) = app.try_state::<crate::App>() {
        if let Some(id) = state.engine.take_address(&req.url, &headers, &file_name, size) {
            let _ = app.emit("address-refreshed", id);
            return;
        }
    }
    // The site the download came from (the page, else the file's server), for exceptions.
    let site = [req.page_url.as_str(), req.referer.as_str(), req.url.as_str()]
        .into_iter()
        .find_map(|u| reqwest::Url::parse(u).ok().and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").to_string())));
    pending::open(app, Pending::File { url: req.url.clone(), file_name, headers, size, site });
}

/// A video quality picked in the page panel.
fn confirm_video(app: &AppHandle, req: MediaRequest, extra: &Value) {
    let ext = extra["ext"].as_str().filter(|e| !e.is_empty()).unwrap_or(if req.audio { "mp3" } else { "mp4" });
    let title = req.title.trim();
    let file_name = if req.is_plain_file() && title.is_empty() {
        file_name_from_url(&req.url)
    } else {
        format!("{}.{ext}", if title.is_empty() { "video" } else { title })
    };
    let label = extra["label"].as_str().unwrap_or("").to_string();
    let size = extra["size"].as_f64().map(|s| s as u64);
    pending::open(app, Pending::Media { req, label, file_name, size });
}

fn human(n: u64) -> String {
    let n = n as f64;
    if n >= 1024f64.powi(3) {
        format!("{:.2} GB", n / 1024f64.powi(3))
    } else {
        format!("{:.1} MB", n / 1024f64.powi(2))
    }
}

/// Downloads for the extension's panel: every running and waiting one (running first),
/// then the latest few of the last hour, with the counts of the first two.
fn jobs(engine: &Manager) -> Value {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let mut list = engine.list();
    list.retain(|d| matches!(d.state, State::Downloading | State::Queued) || now - d.created_at < 3600);
    list.sort_by_key(|d| (d.state != State::Downloading, d.state != State::Queued, std::cmp::Reverse(d.created_at)));
    let downloading = list.iter().filter(|d| d.state == State::Downloading).count();
    let waiting = list.iter().filter(|d| d.state == State::Queued).count();
    list.truncate(downloading + waiting + 3);
    let jobs: Vec<Value> = list.into_iter()
        .map(|d| {
            let percent = match d.total {
                Some(t) if t > 0 => d.downloaded as f64 * 100.0 / t as f64,
                _ if d.state == State::Completed => 100.0,
                _ => -1.0,
            };
            let running = d.state == State::Downloading;
            let eta = match (running, d.total) {
                (true, Some(t)) if d.speed > 0 => {
                    let s = t.saturating_sub(d.downloaded) / d.speed;
                    format!("{}:{:02}", s / 60, s % 60)
                }
                _ => String::new(),
            };
            json!({
                "title": d.file_name,
                "percent": percent,
                "status": match d.state {
                    State::Queued => "Waiting", State::Downloading => "Downloading", State::Paused => "Paused",
                    State::Completed => "Done", State::Error => "Failed",
                },
                "size": d.total.map(human).unwrap_or_default(),
                "speed": if running && d.speed > 0 { format!("{}/s", human(d.speed)) } else { String::new() },
                "eta": eta,
                "done": d.state == State::Completed,
                "failed": d.state == State::Error,
                "detail": d.error.unwrap_or_default(),
            })
        })
        .collect();
    json!({ "jobs": jobs, "downloading": downloading, "waiting": waiting })
}

// ---------------------------------------------------------------- native messaging

/// Chrome starts the host with the extension origin as an argument.
pub fn is_native_host_call() -> bool {
    std::env::args().skip(1).any(|a| a.starts_with("chrome-extension://"))
}

/// Answers the extension's "start" message: launches the app in the tray, detached from
/// the browser's job object so that closing the browser does not close the app.
pub fn run_native_host() {
    let mut stdin = std::io::stdin();
    let mut len = [0u8; 4];
    if stdin.read_exact(&mut len).is_ok() {
        let mut msg = vec![0u8; u32::from_le_bytes(len).min(1 << 20) as usize];
        let _ = stdin.read_exact(&mut msg);
    }
    let ok = std::env::current_exe().is_ok_and(|exe| {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        use std::process::Stdio;
        // No inherited pipes: the browser waits for this host's stdout to close.
        let start = |flags| {
            std::process::Command::new(&exe)
                .arg("--tray")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(flags)
                .spawn()
                .is_ok()
        };
        // Breaking away fails when the caller's job does not allow it; start inside it then.
        start(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB)
            || start(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
    });
    // Diagnostics for "the extension could not start the app".
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::temp_dir().join("downloadmanager-host.log"))
        .and_then(|mut f| writeln!(f, "args={:?} started={ok}", std::env::args().collect::<Vec<_>>()));
    let reply = json!({ "ok": ok }).to_string();
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(&(reply.len() as u32).to_le_bytes());
    let _ = stdout.write_all(reply.as_bytes());
    let _ = stdout.flush();
}

/// Registers this executable as the native messaging host for Chrome and Edge.
pub fn register_native_host(data_dir: &std::path::Path) {
    // Only the installed (release) build, so a development build never takes it over.
    if cfg!(debug_assertions) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let manifest = data_dir.join(format!("{HOST_NAME}.json"));
    let content = json!({
        "name": HOST_NAME,
        "description": "Starts Download Manager",
        "path": exe,
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{EXTENSION_ID}/")],
    });
    if std::fs::create_dir_all(data_dir).is_err() || std::fs::write(&manifest, content.to_string()).is_err() {
        return;
    }
    for browser in [r"Google\Chrome", r"Microsoft\Edge"] {
        use std::os::windows::process::CommandExt;
        let key = format!(r"HKCU\Software\{browser}\NativeMessagingHosts\{HOST_NAME}");
        let _ = std::process::Command::new("reg")
            .args(["add", &key, "/ve", "/t", "REG_SZ", "/d"])
            .arg(&manifest)
            .arg("/f")
            .creation_flags(0x0800_0000)
            .output();
    }
}
