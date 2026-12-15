//! Downloads waiting for the "Download File Info" window (IDM behaviour): links taken
//! over from the browser, videos picked in the page panel and addresses typed in.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use engine::{category_folder, file_name_from_url, AddRequest, MediaRequest};
use serde::Serialize;
use tauri::{AppHandle, Manager as _, State};

use crate::App;

#[derive(Clone)]
pub enum Pending {
    /// A file link (taken over from the browser or typed in).
    File { url: String, file_name: String, headers: Vec<(String, String)>, size: Option<u64>, site: Option<String> },
    /// A video quality picked in the page panel.
    Media { req: MediaRequest, label: String, file_name: String, size: Option<u64> },
}

fn store() -> &'static Mutex<HashMap<u64, Pending>> {
    static S: OnceLock<Mutex<HashMap<u64, Pending>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

fn lock() -> std::sync::MutexGuard<'static, HashMap<u64, Pending>> {
    store().lock().unwrap_or_else(|e| e.into_inner())
}

/// Keeps the request and opens its window (from any thread).
pub fn open(app: &AppHandle, pending: Pending) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    lock().insert(id, pending);
    create_window(app, format!("add-{id}"), format!("add.html?id={id}"), "Download File Info", (600.0, 236.0), true);
}

/// Opens (or brings forward) one of the small windows. Built on a thread of its own, one
/// at a time: building on the event loop's thread, or two at once, can deadlock WebView2
/// on Windows and leave an empty white window behind.
pub fn create_window(app: &AppHandle, label: String, url: String, title: &str, size: (f64, f64), on_top: bool) {
    create_window_with(app, label, url, title, size, on_top, false);
}

pub fn create_window_with(app: &AppHandle, label: String, url: String, title: &str, size: (f64, f64), on_top: bool, resizable: bool) {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let app = app.clone();
    let title = title.to_string();
    std::thread::spawn(move || {
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = app.get_webview_window(&label) {
            let _ = w.unminimize();
            let _ = w.show();
            let _ = w.set_focus();
            return;
        }
        let built = tauri::WebviewWindowBuilder::new(&app, &label, tauri::WebviewUrl::App(url.into()))
            .title(title)
            .inner_size(size.0, size.1)
            .resizable(resizable)
            .maximizable(resizable)
            .minimizable(!on_top)
            .always_on_top(on_top)
            .center()
            .build();
        if let Ok(w) = built {
            let _ = w.set_focus();
        }
    });
}

#[derive(Serialize)]
pub struct View {
    url: String,
    file_name: String,
    /// Folder the file goes to by default (download folder or its category subfolder).
    dir: String,
    category: String,
    size: Option<u64>,
    description: String,
    video: bool,
    /// The same address (or video page) is already in the list: that download.
    duplicate: Option<engine::DownloadInfo>,
}

#[tauri::command]
pub fn get_pending(app: State<App>, id: u64) -> Result<View, String> {
    let p = lock().get(&id).cloned().ok_or("This download is no longer waiting")?;
    // `page`: where it came from, for a site's own folder.
    let (url, page, file_name, size, description, video, duplicate) = match p {
        Pending::File { url, file_name, size, headers, .. } => {
            let duplicate = app.engine.find_duplicate(&url, "");
            let page = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("referer")).map(|(_, v)| v.clone()).unwrap_or_default();
            (url, page, file_name, size, String::new(), false, duplicate)
        }
        Pending::Media { req, label, file_name, size } => {
            let url = if req.page_url.is_empty() { req.url.clone() } else { req.page_url.clone() };
            let duplicate = app.engine.find_duplicate(&req.url, &req.page_url);
            (url, req.referer.clone(), file_name, size, label, true, duplicate)
        }
    };
    Ok(View {
        duplicate,
        dir: app.engine.folder_for_site(&file_name, &[&page, &url]),
        category: category_folder(&file_name).to_string(),
        url,
        file_name,
        size,
        description,
        video,
    })
}

/// Asks the server for the size and real name of a file link.
#[tauri::command]
pub async fn inspect_pending(app: State<'_, App>, id: u64) -> Result<(Option<u64>, Option<String>, bool), String> {
    let Some(Pending::File { url, headers, .. }) = lock().get(&id).cloned() else { return Ok((None, None, false)) };
    let (size, name, page) = app.engine.inspect(&url, &headers).await;
    if let Some(Pending::File { size: s, .. }) = lock().get_mut(&id) {
        *s = size;
    }
    Ok((size, name, page))
}

/// "Resume the existing download" in the duplicate notice: drops this request.
#[tauri::command]
pub fn resume_duplicate(app: State<App>, id: u64, existing: i64) {
    lock().remove(&id);
    app.engine.resume(existing);
}

#[tauri::command]
pub fn confirm_pending(app: State<App>, id: u64, file_name: String, dir: String, start: bool, queue: Option<i64>, checksum: Option<String>) -> Result<(), String> {
    // Checked before the request is taken, so a typo can be corrected in the same dialog.
    engine::parse_checksum(checksum.as_deref().unwrap_or(""))?;
    let p = lock().remove(&id).ok_or("This download is no longer waiting")?;
    let file_name = Some(file_name.trim().to_string()).filter(|n| !n.is_empty());
    let dir = Some(dir.trim().to_string()).filter(|d| !d.is_empty());
    let added = match p {
        Pending::File { url, headers, .. } => app.engine.add(AddRequest { url, file_name, dir, headers, start, queue: false, checksum }),
        Pending::Media { mut req, .. } => {
            req.file_name = file_name;
            req.dir = dir;
            app.engine.add_media(req).inspect(|&new| {
                if !start {
                    app.engine.pause(new);
                }
            })
        }
    };
    let new = added.map_err(|e| e.to_string())?;
    // "Download Later": into the queue picked in the dialog.
    if !start {
        app.engine.set_queue(&[new], Some(queue.unwrap_or(0)));
    }
    Ok(())
}

/// Cancels a waiting download. For a download taken over from the browser, returns its site
/// the second time one of its downloads is cancelled (IDM then offers to leave that site's
/// downloads to the browser).
#[tauri::command]
pub fn cancel_pending(app: State<App>, id: u64) -> Option<String> {
    static CANCELLED: Mutex<Option<HashMap<String, u32>>> = Mutex::new(None);
    let Some(Pending::File { site: Some(site), .. }) = lock().remove(&id) else { return None };
    if engine::site_excepted(&app.engine.settings().capture_exceptions, &site) {
        return None;
    }
    let mut counts = CANCELLED.lock().unwrap_or_else(|e| e.into_inner());
    let n = counts.get_or_insert_default().entry(site.clone()).or_default();
    *n += 1;
    (*n >= 2).then_some(site)
}

/// "Don't take over downloads from this site": adds it to the exception list.
#[tauri::command]
pub fn add_capture_exception(app: State<App>, handle: AppHandle, site: String) -> Result<(), String> {
    let mut s = app.engine.settings();
    let site = site.trim().trim_start_matches("www.").to_ascii_lowercase();
    if !site.is_empty() && !s.capture_exceptions.contains(&site) {
        s.capture_exceptions.push(site);
        app.engine.set_settings(s).map_err(|e| e.to_string())?;
        let _ = tauri::Emitter::emit(&handle, "settings-changed", ());
    }
    Ok(())
}

/// "Add URL" in the main window: the same dialog as for browser links. Also takes a
/// browser's "Copy as cURL" command, whose cookies and headers then go with the download.
#[tauri::command]
pub fn new_download(app: AppHandle, url: String) -> Result<(), String> {
    let (url, headers) = if engine::is_curl(&url) { engine::parse_curl(&url)? } else { (url.trim().to_string(), Vec::new()) };
    let parsed = reqwest::Url::parse(&url).map_err(|_| format!("Invalid address: {url}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Only HTTP and HTTPS addresses are supported".into());
    }
    let file_name = file_name_from_url(parsed.as_str());
    open(&app, Pending::File { url, file_name, headers, size: None, site: None });
    Ok(())
}

/// Keeps the window list tidy: a closed dialog drops its request.
pub fn on_window_closed(label: &str) {
    if let Some(id) = label.strip_prefix("add-").and_then(|s| s.parse().ok()) {
        lock().remove(&id);
    }
}
