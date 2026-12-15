#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bridge;
mod icons;
mod links;
mod pending;
mod series;
mod services;

use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::Arc;

use engine::{AddRequest, DownloadInfo, Event, Manager, Settings};
use std::sync::OnceLock;

use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager as _, RunEvent, State, WindowEvent};

struct App {
    engine: Arc<Manager>,
    /// False when another program holds the extension port.
    bridge: bool,
}

#[tauri::command]
fn list_downloads(app: State<App>) -> Vec<DownloadInfo> {
    app.engine.list()
}

/// Adds one download per non-empty line; returns the errors of lines that failed.
#[tauri::command]
fn add_downloads(app: State<App>, urls: Vec<String>, dir: Option<String>, start: bool) -> Vec<String> {
    urls.iter()
        .map(|u| u.trim())
        .filter(|u| !u.is_empty())
        .filter_map(|url| {
            app.engine
                .add(AddRequest { url: url.into(), dir: dir.clone(), start, ..Default::default() })
                .err()
                .map(|e| e.to_string())
        })
        .collect()
}

#[tauri::command]
fn pause(app: State<App>, ids: Vec<i64>) {
    ids.into_iter().for_each(|id| app.engine.pause(id));
}

#[tauri::command]
fn resume(app: State<App>, ids: Vec<i64>) {
    ids.into_iter().for_each(|id| app.engine.resume(id));
}

#[tauri::command]
fn restart(app: State<App>, ids: Vec<i64>) {
    ids.into_iter().for_each(|id| app.engine.restart(id));
}

#[tauri::command]
async fn remove(app: State<'_, App>, ids: Vec<i64>, delete_file: bool) -> Result<(), String> {
    for id in ids {
        app.engine.remove(id, delete_file).await;
    }
    Ok(())
}

#[tauri::command]
fn open_file(app: State<App>, id: i64) -> Result<(), String> {
    let (_, file, completed) = app.engine.location(id).ok_or("Download not found")?;
    if !completed || !file.exists() {
        return Err("The file does not exist".into());
    }
    Command::new("explorer").arg(file).spawn().map(|_| ()).map_err(|e| e.to_string())
}

#[tauri::command]
fn open_folder(app: State<App>, id: i64) -> Result<(), String> {
    let (dir, file, completed) = app.engine.location(id).ok_or("Download not found")?;
    let mut cmd = Command::new("explorer");
    if completed && file.exists() {
        cmd.raw_arg(format!("/select,\"{}\"", file.display()));
    } else if dir.exists() {
        cmd.arg(dir);
    } else {
        return Err("The folder does not exist".into());
    }
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

/// The progress window's "Speed Limiter" (KB/s, 0 = none) and "Options on completion".
#[tauri::command]
fn set_download_options(app: State<App>, id: i64, speed_limit_kb: u64, on_done: String) {
    app.engine.set_download_options(id, speed_limit_kb, &on_done);
}

/// Runs a finished download's "Options on completion" action.
fn completion_action(app: &AppHandle, id: i64, action: &str) {
    let Some(state) = app.try_state::<App>() else { return };
    match action {
        "open" => {
            let _ = open_file(state, id);
        }
        "folder" => {
            let _ = open_folder(state, id);
        }
        other => services::when_done(app, other),
    }
}

/// IDM's "Refresh download address". Videos are found again by the extension; for a file the
/// page it came from opens in the browser, and the next download of the same file taken over
/// from there continues this one. Returns "video", "page" (opened) or "" (no page known).
#[tauri::command]
fn refresh_address(app: State<App>, id: i64) -> Result<String, String> {
    if app.engine.request_refresh(id) {
        return Ok("video".into());
    }
    let page = app.engine.await_address(id).ok_or("This download cannot get a new address now")?;
    if page.starts_with("http://") || page.starts_with("https://") {
        Command::new("explorer").arg(&page).spawn().map_err(|e| e.to_string())?;
        return Ok("page".into());
    }
    Ok(String::new())
}

#[tauri::command]
fn exit_app(app: AppHandle) {
    app.exit(0);
}

#[tauri::command]
fn bridge_ok(app: State<App>) -> bool {
    app.bridge
}

#[tauri::command]
fn get_settings(app: State<App>) -> Settings {
    app.engine.settings()
}

/// A server limits the user's IP: once, ask whether to download through a proxy list.
fn offer_proxies(app: &AppHandle, id: i64, wait: u64) {
    let Some(state) = app.try_state::<App>() else { return };
    let s = state.engine.settings();
    if s.proxy_rotation || s.proxy_asked {
        return;
    }
    // The question waits in the main window: bringing it to the front could interrupt a
    // game or a full-screen video, and the download goes on anyway.
    let _ = app.emit("rate-limited", serde_json::json!({ "id": id, "wait": wait }));
}

/// After the user turned IP rotation on: the download that was made to wait goes on through
/// the proxy pool (its finished segments are kept). Returns the number of proxies loaded.
#[tauri::command]
async fn use_proxies_now(app: State<'_, App>, id: i64) -> Result<usize, String> {
    for _ in 0..80 {
        let (count, error) = engine::proxy_status();
        if count > 0 {
            app.engine.pause(id);
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            app.engine.resume(id);
            return Ok(count);
        }
        if let Some(e) = error {
            return Err(e);
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    Err("No proxy could be loaded from the list.".into())
}

/// Proxies loaded for IP rotation, and the problem with the list (if any).
#[tauri::command]
fn proxy_status() -> (usize, Option<String>) {
    engine::proxy_status()
}

#[tauri::command]
fn set_settings(app: State<App>, settings: Settings) -> Result<(), String> {
    let (autostart, limit) = (settings.start_with_windows, settings.speed_limit_on);
    app.engine.set_settings(settings).map_err(|e| e.to_string())?;
    apply_autostart(autostart);
    if let Some(item) = TRAY_LIMIT.get() {
        let _ = item.set_checked(limit);
    }
    Ok(())
}

/// The tray's "Speed Limiter" check mark, kept in step with the options.
static TRAY_LIMIT: OnceLock<CheckMenuItem<tauri::Wry>> = OnceLock::new();

fn toggle_speed_limit(app: &AppHandle) {
    let engine = app.state::<App>().engine.clone();
    let mut s = engine.settings();
    s.speed_limit_on = !s.speed_limit_on;
    let on = s.speed_limit_on;
    if engine.set_settings(s).is_ok() {
        if let Some(item) = TRAY_LIMIT.get() {
            let _ = item.set_checked(on);
        }
        let _ = app.emit("settings-changed", ());
    }
}

#[tauri::command]
fn start_queue(app: State<App>, queue: Option<i64>) {
    services::start_queue(&app.engine, queue.unwrap_or(0));
}

#[tauri::command]
fn stop_queue(app: State<App>, queue: Option<i64>) {
    services::stop_queue(&app.engine, queue.unwrap_or(0));
}

#[tauri::command]
fn set_later(app: State<App>, ids: Vec<i64>, later: bool, queue: Option<i64>) {
    app.engine.set_queue(&ids, later.then_some(queue.unwrap_or(0)));
}

#[tauri::command]
fn open_series(app: AppHandle) {
    series::open_window(&app);
}

/// Starts hidden in the tray with Windows, like IDM (Options > Launch on startup).
fn apply_autostart(enabled: bool) {
    // Only the installed (release) build: a development build in the startup list opens
    // a console window at every Windows start.
    if cfg!(debug_assertions) {
        return;
    }
    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    let mut cmd = Command::new("reg");
    if enabled {
        let Ok(exe) = std::env::current_exe() else { return };
        cmd.args(["add", KEY, "/v", "DownloadManager", "/t", "REG_SZ", "/f", "/d"]).arg(format!("\"{}\" --tray", exe.display()));
    } else {
        cmd.args(["delete", KEY, "/v", "DownloadManager", "/f"]);
    }
    let _ = cmd.creation_flags(0x0800_0000).output();
}

#[tauri::command]
async fn pick_folder(window: tauri::WebviewWindow, initial: Option<String>) -> Result<Option<String>, String> {
    let mut dialog = rfd::AsyncFileDialog::new().set_parent(&window);
    if let Some(dir) = initial.filter(|d| std::path::Path::new(d).is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    Ok(dialog.pick_folder().await.map(|f| f.path().to_string_lossy().into_owned()))
}

/// "Export": the given downloads to a text file (one address per line) or IDM's .ef2 file.
/// Returns how many were written (None if the user cancelled).
#[tauri::command]
async fn export_list(app: State<'_, App>, window: tauri::WebviewWindow, ids: Vec<i64>) -> Result<Option<usize>, String> {
    let links = app.engine.export(&ids);
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_file_name("downloads.ef2")
        .add_filter("IDM export file", &["ef2"])
        .add_filter("Text file", &["txt"])
        .save_file()
        .await
    else {
        return Ok(None);
    };
    let path = file.path().to_path_buf();
    let ef2 = path.extension().is_none_or(|e| !e.eq_ignore_ascii_case("txt"));
    let text = if ef2 {
        engine::links::to_ef2(&links)
    } else {
        links.iter().map(|(u, _)| format!("{u}\r\n")).collect()
    };
    std::fs::write(&path, text).map_err(|e| e.to_string())?;
    Ok(Some(links.len()))
}

/// "Import": addresses from a text or .ef2 file go into the main download queue, stopped,
/// like IDM's import. Returns (added, errors); None if the user cancelled.
#[tauri::command]
async fn import_list(app: State<'_, App>, window: tauri::WebviewWindow) -> Result<Option<(usize, Vec<String>)>, String> {
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .add_filter("Download lists", &["ef2", "txt"])
        .add_filter("All files", &["*"])
        .pick_file()
        .await
    else {
        return Ok(None);
    };
    let bytes = std::fs::read(file.path()).map_err(|e| e.to_string())?;
    let links = engine::links::parse(&String::from_utf8_lossy(&bytes));
    if links.is_empty() {
        return Err("The file has no web addresses".into());
    }
    let mut added = 0;
    let mut errors = Vec::new();
    for (url, headers) in links {
        match app.engine.add(AddRequest { url, headers, start: false, ..Default::default() }) {
            Ok(_) => added += 1,
            Err(e) => errors.push(e.to_string()),
        }
    }
    Ok(Some((added, errors)))
}

/// Small IDM-style window for one download (progress, then "Download complete").
#[tauri::command]
fn open_progress(app: AppHandle, id: i64) {
    pending::create_window(&app, format!("dl-{id}"), format!("progress.html?id={id}"), "Download Manager", (520.0, 324.0), false);
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "Open Download Manager", true, None::<&str>)?;
    let limit_on = app.state::<App>().engine.settings().speed_limit_on;
    let limit = CheckMenuItem::with_id(app, "limit", "Speed Limiter", true, limit_on, None::<&str>)?;
    let start = MenuItem::with_id(app, "qstart", "Start Queue", true, None::<&str>)?;
    let stop = MenuItem::with_id(app, "qstop", "Stop Queue", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Exit", true, None::<&str>)?;
    let sep = || PredefinedMenuItem::separator(app);
    let menu = Menu::with_items(app, &[&show, &sep()?, &limit, &start, &stop, &sep()?, &quit])?;
    let _ = TRAY_LIMIT.set(limit);
    let mut tray = TrayIconBuilder::with_id("main")
        .tooltip("Download Manager")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, e| match e.id.as_ref() {
            "show" => show_main(app),
            "limit" => toggle_speed_limit(app),
            "qstart" => services::start_queue(&app.state::<App>().engine, 0),
            "qstop" => services::stop_queue(&app.state::<App>().engine, 0),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, e| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

/// Moves the list and settings from the app's old folders to the new ones
/// and removes its old registry entries. Once the old folder is gone this does nothing.
fn move_old_data() {
    const OLD: &str = "com.mediagrab.app";
    const NEW: &str = "com.ercanworks.downloadmanager";
    let Some(roaming) = std::env::var_os("APPDATA").map(std::path::PathBuf::from) else { return };
    let (old, new) = (roaming.join(OLD), roaming.join(NEW));
    if !old.exists() || new.exists() || std::fs::rename(&old, &new).is_err() {
        return;
    }
    for suffix in ["", "-shm", "-wal"] {
        let _ = std::fs::rename(new.join(format!("mediagrab.db{suffix}")), new.join(format!("downloadmanager.db{suffix}")));
    }
    let _ = std::fs::remove_file(new.join("com.mediagrab.launcher.json"));
    // The windows' own saved state (column widths etc.).
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from) {
        let _ = std::fs::rename(local.join(OLD), local.join(NEW));
    }
    for args in [
        &[r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "MediaGrab"][..],
        &[r"HKCU\Software\Google\Chrome\NativeMessagingHosts\com.mediagrab.launcher"],
        &[r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.mediagrab.launcher"],
    ] {
        let _ = Command::new("reg").arg("delete").args(args).arg("/f").creation_flags(0x0800_0000).output();
    }
}

fn main() {
    if bridge::is_native_host_call() {
        bridge::run_native_host();
        return;
    }
    move_old_data();
    let mut builder = tauri::Builder::default();
    // Must be the first plugin: a second launch only brings the running window forward.
    // A test copy on its own port (DOWNLOADMANAGER_PORT) runs next to the installed one.
    if std::env::var_os("DOWNLOADMANAGER_PORT").is_none() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main(app)));
    }
    let app = builder
        .setup(|app| {
            let handle = app.handle().clone();
            let mut data_dir = app.path().app_data_dir()?;
            // A test copy on its own port keeps its own list and settings.
            if let Ok(port) = std::env::var("DOWNLOADMANAGER_PORT") {
                data_dir = data_dir.join(format!("test-{port}"));
            }
            let db = data_dir.join("downloadmanager.db");
            let emitter = handle.clone();
            let engine = tauri::async_runtime::block_on(async move {
                Manager::new(&db, move |event| {
                    let _ = match event {
                        Event::Updated(list) => emitter.emit("downloads", list),
                        Event::Removed(id) => emitter.emit("removed", id),
                        Event::Refresh { .. } => {
                            series::refresh_requested();
                            Ok(())
                        }
                        Event::RateLimited { id, wait } => {
                            // Not from the engine's callback: reading the settings calls the engine.
                            let h = emitter.clone();
                            std::thread::spawn(move || offer_proxies(&h, id, wait));
                            Ok(())
                        }
                        Event::Done { id, action } => {
                            let h = emitter.clone();
                            std::thread::spawn(move || completion_action(&h, id, &action));
                            Ok(())
                        }
                    };
                })
            })?;
            let engine = Arc::new(engine);
            let bridge = bridge::start(engine.clone(), handle.clone());
            bridge::register_native_host(&data_dir);
            apply_autostart(engine.settings().start_with_windows);
            services::spawn_scheduler(handle.clone(), engine.clone());
            services::spawn_clipboard(handle.clone(), engine.clone());
            engine::warm_ytdlp();
            services::spawn_ytdlp_update(data_dir.clone());
            app.manage(App { engine, bridge });
            // A test copy (own port) has no tray icon: it is stopped from outside, and Windows
            // keeps the icon of a killed process until the mouse passes over it.
            if std::env::var_os("DOWNLOADMANAGER_PORT").is_none() {
                build_tray(app)?;
            }
            if !std::env::args().any(|a| a == "--tray") {
                show_main(&handle);
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps downloads running in the tray.
            if let (WindowEvent::CloseRequested { api, .. }, "main") = (event, window.label()) {
                api.prevent_close();
                let _ = window.hide();
            }
            if let WindowEvent::Destroyed = event {
                pending::on_window_closed(window.label());
                links::on_window_closed(window.label());
                // Closing the series window stops its run.
                if window.label() == "series" {
                    series::series_stop();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            list_downloads,
            add_downloads,
            pause,
            resume,
            restart,
            remove,
            open_file,
            open_folder,
            bridge_ok,
            icons::file_icon,
            start_queue,
            stop_queue,
            set_later,
            open_series,
            series::series_start,
            series::series_stop,
            series::series_state,
            pending::get_pending,
            pending::inspect_pending,
            pending::confirm_pending,
            pending::cancel_pending,
            pending::new_download,
            pending::resume_duplicate,
            pending::add_capture_exception,
            links::get_links,
            links::add_links,
            links::cancel_links,
            refresh_address,
            set_download_options,
            export_list,
            import_list,
            exit_app,
            open_progress,
            get_settings,
            set_settings,
            proxy_status,
            use_proxies_now,
            pick_folder
        ])
        .build(tauri::generate_context!())
        .expect("failed to start Download Manager");

    app.run(|app, event| {
        if let RunEvent::Exit = event {
            // Stop connections cleanly and save positions; downloads continue on next start.
            let engine = app.state::<App>().engine.clone();
            tauri::async_runtime::block_on(engine.shutdown());
        }
    });
}
